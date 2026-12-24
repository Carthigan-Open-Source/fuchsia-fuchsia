// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include <dirent.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <strings.h>
#include <sys/epoll.h>
#include <sys/fsuid.h>
#include <sys/inotify.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/personality.h>
#include <sys/ptrace.h>
#include <sys/resource.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <termios.h>
#include <unistd.h>
#include <zircon/compiler.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <limits>
#include <memory>
#include <mutex>
#include <optional>
#include <string_view>
#include <thread>
#include <unordered_map>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/fuse.h>
#include <linux/magic.h>

#include "src/lib/files/file.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#ifndef FUSE_SUPER_MAGIC
#define FUSE_SUPER_MAGIC 0x65735546
#endif  // FUSE_SUPER_MAGIC

#ifndef FUSE_SETXATTR_EXT
#define FUSE_SETXATTR_EXT (1u << 29)
#endif  // FUSE_SETXATTR_EXT

#ifndef SYS_faccessat2
#define SYS_faccessat2 439
#endif  // SYS_faccessat2

#ifndef FUSE_COMPAT_SETXATTR_IN_SIZE
#define FUSE_COMPAT_SETXATTR_IN_SIZE 8
#endif  // FUSE_COMPAT_SETXATTR_IN_SIZE

constexpr uint32_t kFuseSetXAttrExt = static_cast<uint32_t>(FUSE_SETXATTR_EXT);
constexpr size_t kFuseExtSetXAttrInSize = 16;

#ifndef FUSE_EXPIRE_ONLY
#define FUSE_EXPIRE_ONLY (1 << 0)
#endif  // FUSE_EXPIRE_ONLY

#define OK_OR_RETURN(x) \
  {                     \
    auto result = (x);  \
    if (!result) {      \
      return result;    \
    }                   \
  }

constexpr char kOverlayFsPath[] = "OVERLAYFS_PATH";

class FuseTest : public ::testing::Test {
 public:
  void SetUp() override {
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
    }
  }

  void TearDown() override {
    if (base_dir_) {
      EXPECT_TRUE(fork_helper_.KillChildren());
      if (umount2(GetMountDir().c_str(), MNT_DETACH) != 0) {
        FAIL() << "Unable to umount: " << strerror(errno);
      }
      base_dir_.reset();
    }
  }

 protected:
  std::string GetOverlayFsPath() {
    if (getenv(kOverlayFsPath)) {
      return getenv(kOverlayFsPath);
    } else {
      return test_helper::GetTestResourcePath("fuse-overlayfs");
    }
  }

  std::string GetMountDir() { return base_dir_->path() + "/merge"; }

  testing::AssertionResult MkDir(const std::string& directory) {
    if (mkdir(directory.c_str(), 0700) != 0) {
      return testing::AssertionFailure()
             << "Unable to create '" << directory << "': " << strerror(errno);
    }
    return testing::AssertionSuccess();
  }

  testing::AssertionResult Mount() {
    if (access(GetOverlayFsPath().c_str(), R_OK | X_OK) != 0) {
      return testing::AssertionFailure()
             << "Unable to find fuse binary at: " << GetOverlayFsPath() << "(set OVERLAYFS_PATH)";
    }

    test_helper::ScopedTempDir base_dir;
    if (base_dir.path().empty()) {
      return testing::AssertionFailure()
             << "Unable to create temporary directory: " << strerror(errno);
    }
    std::string lowerdir = base_dir.path() + "/lower";
    OK_OR_RETURN(MkDir(lowerdir));
    std::string upperdir = base_dir.path() + "/upper";
    OK_OR_RETURN(MkDir(upperdir));
    std::string workdir = base_dir.path() + "/work";
    OK_OR_RETURN(MkDir(workdir));
    std::string mergedir = base_dir.path() + "/merge";
    OK_OR_RETURN(MkDir(mergedir));
    std::string witness_name = "witness";
    {
      fbl::unique_fd witness(open((lowerdir + "/" + witness_name).c_str(), O_RDWR | O_CREAT, 0600));
      if (!witness.is_valid()) {
        return testing::AssertionFailure() << "Unable to create witness file: " << strerror(errno);
      }
      if (write(witness.get(), "hello\n", 6) != 6) {
        return testing::AssertionFailure()
               << "Unable to insert data in witness file: " << strerror(errno);
      }
    }
    pid_t child_pid = fork_helper_.RunInForkedProcess([&] {
      std::string configuration =
          "lowerdir=" + lowerdir + ",upperdir=" + upperdir + ",workdir=" + workdir;
      execl(GetOverlayFsPath().c_str(), GetOverlayFsPath().c_str(), "-f", "-o",
            configuration.c_str(), mergedir.c_str(), nullptr);
    });
    if (child_pid <= 0) {
      return testing::AssertionFailure() << "Unable to fork to start the fuse server process";
    }
    base_dir_ = std::move(base_dir);

    std::string witness = mergedir + "/" + witness_name;
    for (int i = 0; i < 100 && access(witness.c_str(), R_OK) != 0; ++i) {
      usleep(100000);
    }
    if (access(witness.c_str(), R_OK) != 0) {
      return testing::AssertionFailure() << "Unable to see witness file. Mount failed?";
    }
    return testing::AssertionSuccess();
  }

  test_helper::ForkHelper fork_helper_;
  std::optional<test_helper::ScopedTempDir> base_dir_;
};

class Node {
 public:
  virtual ~Node() {}

  void SetPermissions(uint32_t perms) {
    std::lock_guard guard(mtx_);
    perms_ = perms;
  }

  void SetSize(uint64_t size) {
    std::lock_guard guard(mtx_);
    size_ = size;
  }

  void SetEntryValidDuration(uint64_t secs) {
    std::lock_guard guard(mtx_);
    entry_valid_secs_ = secs;
  }

  void SetAttrValidDuration(uint64_t secs) {
    std::lock_guard guard(mtx_);
    attr_valid_secs_ = secs;
  }

  void IncrementNlink() {
    std::lock_guard guard(mtx_);
    nlink_++;
  }

  void DecrementNlink() {
    std::lock_guard guard(mtx_);
    EXPECT_GT(nlink_, 0u);
    nlink_--;
  }

  uint64_t UpdateNodeid(uint64_t id) {
    std::lock_guard guard(mtx_);
    std::swap(id, id_);
    return id;
  }

  void IncrementGeneration() {
    std::lock_guard guard(mtx_);
    generation_++;
  }

  void PopulateAttrLocked(fuse_attr& attr) __TA_REQUIRES(mtx_) {
    attr = {
        .ino = id_,
        .size = size_,
        .mode = type_ | perms_,
        .nlink = nlink_,
    };
  }

  void PopulateAttr(fuse_attr_out& attr_out) {
    std::lock_guard guard(mtx_);
    attr_out = {
        .attr_valid = attr_valid_secs_,
    };
    PopulateAttrLocked(attr_out.attr);
  }

  void PopulateEntry(fuse_entry_out& entry_out) {
    std::lock_guard guard(mtx_);
    entry_out = {
        .nodeid = id_,
        .generation = generation_,
        .entry_valid = entry_valid_secs_,
        .attr_valid = attr_valid_secs_,
    };
    PopulateAttrLocked(entry_out.attr);
  }

 protected:
  Node(uint32_t type, uint64_t id) : type_(type), id_(id) {}

 private:
  uint32_t type_;

  std::mutex mtx_;
  uint64_t id_ __TA_GUARDED(mtx_) = 0;
  uint64_t generation_ __TA_GUARDED(mtx_) = 1;
  uint64_t entry_valid_secs_ __TA_GUARDED(mtx_) = 0;
  uint64_t attr_valid_secs_ __TA_GUARDED(mtx_) = 0;
  uint32_t perms_ __TA_GUARDED(mtx_) = S_IRWXU | S_IRWXG | S_IRWXO;
  uint64_t size_ __TA_GUARDED(mtx_) = 0;
  uint32_t nlink_ __TA_GUARDED(mtx_) = 1;
};

class Directory : public Node {
 public:
  Directory(uint64_t id) : Node(S_IFDIR, id) {}

  void AddChild(const std::string& name, std::shared_ptr<Node> node) { children_[name] = node; }

  std::shared_ptr<Node> RemoveChild(const std::string& name) {
    auto iter = children_.find(name);
    if (iter == children_.end()) {
      return nullptr;
    } else {
      std::shared_ptr<Node> node = iter->second;
      children_.erase(iter);
      return node;
    }
  }

  std::shared_ptr<Node> Lookup(const std::string& name) {
    auto it = children_.find(name);
    if (it == children_.end()) {
      return nullptr;
    }
    return it->second;
  }

 private:
  std::unordered_map<std::string, std::shared_ptr<Node>> children_;
};

class File : public Node {
 public:
  File(uint64_t id) : Node(S_IFREG, id) {}
};

class Symlink : public Node {
 public:
  Symlink(uint64_t id, std::string target) : Node(S_IFLNK, id), target_(std::move(target)) {
    SetSize(target_.size());
  }
  const std::string& target() const { return target_; }

 private:
  std::string target_;
};

class FileSystem {
 public:
  FileSystem() {
    root_ = std::shared_ptr<Directory>(new Directory(FUSE_ROOT_ID));

    std::lock_guard guard(mtx_);
    nodes_[FUSE_ROOT_ID] = root_;
  }

  void UpdateNodeId(const std::shared_ptr<Node>& node) {
    std::lock_guard guard(mtx_);
    uint64_t new_nodeid = AllocateNodeIdLocked();
    nodes_[new_nodeid] = node;
    uint64_t old_nodeid = node->UpdateNodeid(new_nodeid);
    EXPECT_EQ(nodes_.erase(old_nodeid), 1u);
  }

  const std::shared_ptr<Directory>& RootDir() const { return root_; }

  template <class T, typename F>
  std::shared_ptr<T> AddNodeAt(const std::shared_ptr<Directory>& at, const std::string& name,
                               F builder) {
    std::lock_guard guard(mtx_);
    uint64_t nodeid = AllocateNodeIdLocked();
    std::shared_ptr<T> node = builder(nodeid);
    nodes_[nodeid] = node;
    at->AddChild(name, node);
    return node;
  }

  std::shared_ptr<Directory> AddDirAt(const std::shared_ptr<Directory>& at,
                                      const std::string& name) {
    return AddNodeAt<Directory>(
        at, name, [](uint64_t nodeid) { return std::make_shared<Directory>(nodeid); });
  }

  std::shared_ptr<Directory> AddDirAtRoot(const std::string& name) {
    return AddDirAt(RootDir(), name);
  }

  std::shared_ptr<File> AddFileAt(const std::shared_ptr<Directory>& at, const std::string& name) {
    return AddNodeAt<File>(at, name,
                           [](uint64_t nodeid) { return std::make_shared<File>(nodeid); });
  }

  std::shared_ptr<File> AddFileAtRoot(const std::string& name) {
    return AddFileAt(RootDir(), name);
  }

  std::shared_ptr<Symlink> AddSymlinkAt(const std::shared_ptr<Directory>& at,
                                        const std::string& name, const std::string& target) {
    return AddNodeAt<Symlink>(
        at, name, [&](uint64_t nodeid) { return std::make_shared<Symlink>(nodeid, target); });
  }

  std::shared_ptr<Symlink> AddSymlinkAtRoot(const std::string& name, const std::string& target) {
    return AddSymlinkAt(RootDir(), name, target);
  }

  std::shared_ptr<Node> Lookup(uint64_t nodeid) {
    std::lock_guard guard(mtx_);
    auto it = nodes_.find(nodeid);
    if (it == nodes_.end()) {
      return nullptr;
    }
    return it->second;
  }

  bool Rename(const std::shared_ptr<Directory>& source_dir, const std::string& name,
              const std::shared_ptr<Directory>& target_dir, const std::string& target_name) {
    auto maybe_node = source_dir->RemoveChild(name);
    if (!maybe_node) {
      return false;
    }
    target_dir->AddChild(target_name, maybe_node);
    return true;
  }

 private:
  uint64_t AllocateNodeIdLocked() __TA_REQUIRES(mtx_) { return next_nodeid_++; }

  std::shared_ptr<Directory> root_;

  std::mutex mtx_;
  uint64_t next_nodeid_ __TA_GUARDED(mtx_) = FUSE_ROOT_ID + 1;
  std::unordered_map<uint64_t, std::shared_ptr<Node>> nodes_ __TA_GUARDED(mtx_);
};

class FuseServer {
 public:
  FuseServer() : FuseServer(0) {}
  FuseServer(uint32_t want_init_flags) : want_init_flags_(want_init_flags) {
    int pipefds[2];
    EXPECT_EQ(pipe(pipefds), 0);
    interrupt_pipe_read_.reset(pipefds[0]);
    interrupt_pipe_write_.reset(pipefds[1]);
  }

  virtual ~FuseServer() = default;

  // Core IO function, which reads incoming FUSE messages and processes them, returning true if
  // FUSE data was processed (and therefore this function should be called again), or false if
  // there was either an exception during processing or the interrupt_pipe_ signaled that we should
  // no longer service requests.
  bool ServeOnce() {
    std::vector<std::byte> buffer;

    // Poll both the FUSE node and the interrupt pipe. The latter will be written to during Stop()
    // in order to signal that we should flush the FUSE node and exit from the serving IO process.
    struct pollfd fds[2];
    fds[0].fd = fuse_fd_.get();
    fds[0].events = POLLIN;
    fds[1].fd = interrupt_pipe_read_.get();
    fds[1].events = POLLIN;
    HANDLE_EINTR(poll(fds, 2, -1));

    bool continue_server_processing = true;
    if (fds[0].revents & POLLERR) {
      // POLLERR on the fuse_fd_ is semi-expected when the file descriptor has been closed, for
      // instance when the kernel unmounts the backing directory. This is exercised specifically
      // in the InvalidateMountDir test case, which implicitly unmounts the backing dir.
      continue_server_processing = false;
    } else if (fds[0].revents & POLLIN) {
      // When the poll event came from the fuse_fd_, process it normally.
      continue_server_processing = true;
      EXPECT_TRUE(ReadRequest(&buffer));
      EXPECT_TRUE(HandleFuseMessage(buffer));
    } else if (fds[1].revents & POLLIN) {
      // If the poll event came from interrupt_pipe_, then it's a signal to flush any remaining
      // requests from the FUSE node and complete the server loop;
      continue_server_processing = false;
      while (poll(&fds[0], 1, 0) > 0 && !(fds[0].revents & POLLERR) && (fds[0].revents & POLLIN)) {
        if (!ReadRequest(&buffer))
          break;
        EXPECT_TRUE(HandleFuseMessage(buffer));
      }
    } else {
      // For unexpected events, add a failure and log. This could mean, for example, that the
      // fuse_fd_ received an unexpected event which may indicate a change in behavior. It could
      // also mean that the interrupt_pipe_ closed unexpectedly, indicating a FuseServer teardown
      // that we didn't anticipate (e.g. the test didn't gracefully Stop()).
      continue_server_processing = false;
      ADD_FAILURE() << "Unexpected poll() signal. fuse_fd_ events: " << fds[0].revents
                    << ", interrupt_pipe_ events: " << fds[1].revents;
    }

    return continue_server_processing;
  }

  void Stop() {
    // Write data to the interrupt pipe. The actual data is arbitrary, and only used as a
    // signaling mechanism in the ServeOnce() polling of incoming data.
    char c = 'Q';
    ssize_t actual = HANDLE_EINTR(write(interrupt_pipe_write_.get(), &c, 1));
    EXPECT_EQ(1, actual) << "Graceful stop of the FuseServer has failed!";
  }

  FileSystem& fs() { return fs_; }
  const fbl::unique_fd& fuse_fd() { return fuse_fd_; }
  uint32_t init_flags2() const { return init_flags2_; }
  uint32_t want_init_flags() const { return want_init_flags_; }
  uint32_t kernel_init_flags() const { return kernel_init_flags_.load(std::memory_order_acquire); }
  uint32_t negotiated_init_flags() const {
    return negotiated_init_flags_.load(std::memory_order_acquire);
  }

  testing::AssertionResult Mount(const std::string& path, uint64_t mount_flags = 0,
                                 const std::string& extra_mount_options = "") {
    OK_OR_RETURN(OpenFuseDevice());

    struct stat stat_buffer;
    if (stat(path.c_str(), &stat_buffer) == -1) {
      return testing::AssertionFailure() << "Failed to stat mount path: " << strerror(errno);
    }

    std::string options =
        fxl::StringPrintf("fd=%i,rootmode=%o,user_id=%u,group_id=%u", fuse_fd_.get(),
                          stat_buffer.st_mode & S_IFMT, getuid(), getgid());
    if (!extra_mount_options.empty()) {
      options += "," + extra_mount_options;
    }
    if (mount("fuse", path.c_str(), "fuse", mount_flags, options.c_str()) == -1) {
      return testing::AssertionFailure() << "Failed to mount fuse device: " << strerror(errno);
    }
    return testing::AssertionSuccess();
  }

  template <typename R = void>
  R WaitForInit(std::function<R()> f = std::function<R()>()) {
    std::unique_lock guard(init_mtx_);
    init_cv_.wait(guard, [&]() { return init_done_; });
    if (f) {
      return f();
    }
    return R();
  }

  testing::AssertionResult SendInitResponse(const fuse_in_header& in_header, uint32_t flags,
                                            uint32_t flags2 = 0) {
    negotiated_init_flags_.store(kernel_init_flags_.load(std::memory_order_acquire) & flags,
                                 std::memory_order_release);
    fuse_init_out init_out = {
        .major = FUSE_KERNEL_VERSION,
        .minor = FUSE_KERNEL_MINOR_VERSION,
        .flags = flags,
    };
    init_out.unused[1] = flags2;
    return WriteStructResponse(in_header, init_out);
  }

 protected:
  testing::AssertionResult HandleFuseMessage(const std::vector<std::byte>& message) {
    if (message.size() < sizeof(fuse_in_header)) {
      return testing::AssertionFailure() << "Message size too small; got " << message.size()
                                         << ", want at least " << sizeof(fuse_in_header);
    }

    // Copy out of |message| to make sure we access an aligned |fuse_in_header|.
    struct fuse_in_header in_header;
    memcpy(&in_header, message.data(), sizeof(in_header));

    // The operation-specific payload for the fuse request begins after the header.
    const void* in_payload = message.data() + sizeof(in_header);

    std::shared_ptr<Node> node;
    // Attempt node lookup, as it is necessary for most operations, replying with ENOENT if lookup
    // fails. For init, forget, and interrupt operations, the node may be nonexistent, so skip the
    // lookup.
    if (in_header.opcode != FUSE_INIT && in_header.opcode != FUSE_FORGET &&
        in_header.opcode != FUSE_BATCH_FORGET && in_header.opcode != FUSE_INTERRUPT) {
      node = fs_.Lookup(in_header.nodeid);
      if (!node) {
        return WriteDataFreeResponse(in_header, -ENOENT);
      }
    }

    switch (in_header.opcode) {
      case FUSE_INIT: {
        struct fuse_init_in init_in = {};
        const size_t payload_size = message.size() - sizeof(fuse_in_header);
        if (payload_size < offsetof(fuse_init_in, flags) + sizeof(init_in.flags)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        memcpy(&init_in, in_payload, std::min(payload_size, sizeof(init_in)));
        kernel_init_flags_.store(init_in.flags, std::memory_order_release);
        if (payload_size >= 20) {
          uint32_t flags2 = 0;
          memcpy(&flags2, reinterpret_cast<const char*>(in_payload) + 16, sizeof(flags2));
          init_flags2_ = flags2;
        }
        OK_OR_RETURN(HandleInit(in_header, &init_in));
        break;
      }
      case FUSE_ACCESS: {
        struct fuse_access_in access_in = {};
        memcpy(&access_in, in_payload, sizeof(access_in));
        OK_OR_RETURN(HandleAccess(node, in_header, &access_in));
        break;
      }
      case FUSE_CREATE: {
        struct fuse_create_in create_in = {};
        memcpy(&create_in, in_payload, sizeof(create_in));
        OK_OR_RETURN(HandleCreate(node, in_header, &create_in,
                                  reinterpret_cast<const char*>(in_payload) + sizeof(create_in)));
        break;
      }
      case FUSE_GETATTR: {
        struct fuse_getattr_in getattr_in = {};
        memcpy(&getattr_in, in_payload, sizeof(getattr_in));
        OK_OR_RETURN(HandleGetAttr(node, in_header, &getattr_in));
        break;
      }
      case FUSE_SETATTR: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_setattr_in)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_setattr_in setattr_in = {};
        memcpy(&setattr_in, in_payload, sizeof(setattr_in));
        OK_OR_RETURN(HandleSetAttr(node, in_header, &setattr_in));
        break;
      }
      case FUSE_LOOKUP: {
        OK_OR_RETURN(HandleLookup(node, in_header, reinterpret_cast<const char*>(in_payload)));
        break;
      }
      case FUSE_MKNOD: {
        struct fuse_mknod_in mknod_in = {};
        memcpy(&mknod_in, in_payload, sizeof(mknod_in));
        OK_OR_RETURN(HandleMknod(node, in_header, &mknod_in,
                                 reinterpret_cast<const char*>(in_payload) + sizeof(mknod_in)));
        break;
      }
      case FUSE_MKDIR: {
        struct fuse_mkdir_in mkdir_in = {};
        memcpy(&mkdir_in, in_payload, sizeof(mkdir_in));
        OK_OR_RETURN(HandleMkdir(node, in_header, &mkdir_in,
                                 reinterpret_cast<const char*>(in_payload) + sizeof(mkdir_in)));
        break;
      }
      case FUSE_SYMLINK: {
        const char* name = reinterpret_cast<const char*>(in_payload);
        const char* target = name + strlen(name) + 1;
        OK_OR_RETURN(HandleSymlink(node, in_header, name, target));
        break;
      }
      case FUSE_OPENDIR:
      case FUSE_OPEN: {
        struct fuse_open_in open_in = {};
        memcpy(&open_in, in_payload, sizeof(open_in));
        OK_OR_RETURN(HandleOpen(node, in_header, &open_in));
        break;
      }
      case FUSE_FLUSH: {
        struct fuse_flush_in flush_in = {};
        memcpy(&flush_in, in_payload, sizeof(flush_in));
        OK_OR_RETURN(HandleFlush(node, in_header, &flush_in));
        break;
      }
      case FUSE_READ: {
        struct fuse_read_in read_in = {};
        memcpy(&read_in, in_payload, sizeof(read_in));
        OK_OR_RETURN(HandleRead(node, in_header, &read_in));
        break;
      }
      case FUSE_WRITE: {
        struct fuse_write_in write_in = {};
        memcpy(&write_in, in_payload, sizeof(write_in));
        OK_OR_RETURN(HandleWrite(node, in_header, &write_in,
                                 reinterpret_cast<const char*>(in_payload) + sizeof(write_in)));
        break;
      }
      case FUSE_FSYNCDIR:
      case FUSE_FSYNC: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_fsync_in)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_fsync_in fsync_in = {};
        memcpy(&fsync_in, in_payload, sizeof(fsync_in));
        OK_OR_RETURN(HandleFsync(node, in_header, &fsync_in));
        break;
      }
      case FUSE_RELEASEDIR:
      case FUSE_RELEASE: {
        struct fuse_release_in release_in = {};
        memcpy(&release_in, in_payload, sizeof(release_in));
        OK_OR_RETURN(HandleRelease(node, in_header, &release_in));
        break;
      }
      case FUSE_GETXATTR: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_getxattr_in)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_getxattr_in getxattr_in = {};
        memcpy(&getxattr_in, in_payload, sizeof(getxattr_in));
        const char* name = reinterpret_cast<const char*>(in_payload) + sizeof(getxattr_in);
        const size_t remaining = message.size() - sizeof(fuse_in_header) - sizeof(getxattr_in);
        if (strnlen(name, remaining) == remaining) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        OK_OR_RETURN(HandleGetXAttr(node, in_header, &getxattr_in, name));
        break;
      }
      case FUSE_SETXATTR: {
        const size_t setxattr_hdr_size =
            (negotiated_init_flags_.load(std::memory_order_acquire) & kFuseSetXAttrExt) != 0
                ? kFuseExtSetXAttrInSize
                : FUSE_COMPAT_SETXATTR_IN_SIZE;
        if (message.size() < sizeof(fuse_in_header) + setxattr_hdr_size) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_setxattr_in setxattr_in = {};
        memcpy(&setxattr_in, in_payload, std::min(setxattr_hdr_size, sizeof(setxattr_in)));
        const char* name = reinterpret_cast<const char*>(in_payload) + setxattr_hdr_size;
        const size_t remaining = message.size() - sizeof(fuse_in_header) - setxattr_hdr_size;
        const size_t name_len = strnlen(name, remaining);
        if (name_len == remaining) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        const size_t remaining_after_name = remaining - name_len - 1;
        if (remaining_after_name < setxattr_in.size) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        const void* value = name + name_len + 1;
        OK_OR_RETURN(HandleSetXAttr(node, in_header, &setxattr_in, name, value));
        break;
      }
      case FUSE_REMOVEXATTR: {
        const char* name = reinterpret_cast<const char*>(in_payload);
        const size_t remaining = message.size() - sizeof(fuse_in_header);
        if (strnlen(name, remaining) == remaining) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        OK_OR_RETURN(HandleRemoveXAttr(node, in_header, name));
        break;
      }
      case FUSE_LISTXATTR: {
        OK_OR_RETURN(HandleXAttr(node, in_header));
        break;
      }
      case FUSE_BATCH_FORGET: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_batch_forget_in)) {
          return testing::AssertionFailure()
                 << "FUSE_BATCH_FORGET message too small; got " << message.size()
                 << ", want at least " << sizeof(fuse_in_header) + sizeof(fuse_batch_forget_in);
        }
        struct fuse_batch_forget_in batch_forget_in = {};
        memcpy(&batch_forget_in, in_payload, sizeof(batch_forget_in));
        const size_t payload_bytes =
            message.size() - sizeof(fuse_in_header) - sizeof(fuse_batch_forget_in);
        if (batch_forget_in.count > payload_bytes / sizeof(fuse_forget_one)) {
          return testing::AssertionFailure() << "FUSE_BATCH_FORGET count " << batch_forget_in.count
                                             << " exceeds payload size " << payload_bytes;
        }
        std::vector<fuse_forget_one> forgets(batch_forget_in.count);
        if (batch_forget_in.count > 0) {
          memcpy(forgets.data(),
                 reinterpret_cast<const std::byte*>(in_payload) + sizeof(batch_forget_in),
                 batch_forget_in.count * sizeof(fuse_forget_one));
        }
        OK_OR_RETURN(HandleBatchForget(in_header, &batch_forget_in, forgets));
        break;
      }
      case FUSE_INTERRUPT: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_interrupt_in)) {
          return testing::AssertionFailure()
                 << "FUSE_INTERRUPT message too small; got " << message.size() << ", want at least "
                 << sizeof(fuse_in_header) + sizeof(fuse_interrupt_in);
        }
        struct fuse_interrupt_in interrupt_in = {};
        memcpy(&interrupt_in, in_payload, sizeof(interrupt_in));
        OK_OR_RETURN(HandleInterrupt(in_header, &interrupt_in));
        break;
      }
      case FUSE_FORGET: {
        struct fuse_forget_in forget_in = {};
        memcpy(&forget_in, in_payload, sizeof(forget_in));
        OK_OR_RETURN(HandleForget(in_header, &forget_in));
        break;
      }
      case FUSE_LINK: {
        struct fuse_link_in link_in = {};
        memcpy(&link_in, in_payload, sizeof(link_in));
        OK_OR_RETURN(HandleLink(node, in_header, &link_in,
                                reinterpret_cast<const char*>(in_payload) + sizeof(link_in)));
        break;
      }
      case FUSE_UNLINK: {
        OK_OR_RETURN(HandleUnlink(node, in_header, reinterpret_cast<const char*>(in_payload)));
        break;
      }
      case FUSE_RENAME: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_rename_in)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_rename_in rename_in = {};
        memcpy(&rename_in, in_payload, sizeof(rename_in));
        struct fuse_rename2_in rename2_in = {.newdir = rename_in.newdir, .flags = 0};
        const char* name = nullptr;
        const char* target_name = nullptr;
        if (!ParseTwoNullTerminatedNames(
                reinterpret_cast<const char*>(in_payload) + sizeof(rename_in),
                message.size() - sizeof(fuse_in_header) - sizeof(rename_in), &name, &target_name)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        OK_OR_RETURN(HandleRename(node, in_header, &rename2_in, name, target_name));
        break;
      }
      case FUSE_RENAME2: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_rename2_in)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_rename2_in rename_in = {};
        memcpy(&rename_in, in_payload, sizeof(rename_in));
        const char* name = nullptr;
        const char* target_name = nullptr;
        if (!ParseTwoNullTerminatedNames(
                reinterpret_cast<const char*>(in_payload) + sizeof(rename_in),
                message.size() - sizeof(fuse_in_header) - sizeof(rename_in), &name, &target_name)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        OK_OR_RETURN(HandleRename(node, in_header, &rename_in, name, target_name));
        break;
      }
      case FUSE_READLINK: {
        OK_OR_RETURN(HandleReadlink(node, in_header));
        break;
      }
      case FUSE_STATFS: {
        OK_OR_RETURN(HandleStatfs(node, in_header));
        break;
      }
      case FUSE_FALLOCATE: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_fallocate_in)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_fallocate_in fallocate_in = {};
        memcpy(&fallocate_in, in_payload, sizeof(fallocate_in));
        OK_OR_RETURN(HandleFallocate(node, in_header, &fallocate_in));
        break;
      }
      case FUSE_LSEEK: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_lseek_in)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_lseek_in lseek_in = {};
        memcpy(&lseek_in, in_payload, sizeof(lseek_in));
        OK_OR_RETURN(HandleLseek(node, in_header, &lseek_in));
        break;
      }
      case FUSE_POLL: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_poll_in)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_poll_in poll_in = {};
        memcpy(&poll_in, in_payload, sizeof(poll_in));
        OK_OR_RETURN(HandlePoll(node, in_header, &poll_in));
        break;
      }
      case FUSE_READDIR: {
        if (message.size() < sizeof(fuse_in_header) + sizeof(fuse_read_in)) {
          return WriteDataFreeResponse(in_header, -EINVAL);
        }
        struct fuse_read_in read_in = {};
        memcpy(&read_in, in_payload, sizeof(read_in));
        OK_OR_RETURN(HandleReaddir(node, in_header, &read_in));
        break;
      }
      case FUSE_COPY_FILE_RANGE:
      // FUSE_COPY_FILE_RANGE_64 (Linux 6.8+, absent from older UAPI headers).
      case 53: {
        OK_OR_RETURN(WriteDataFreeResponse(in_header, -ENOSYS));
        break;
      }
      default:
        return testing::AssertionFailure() << "Unknown FUSE opcode: " << in_header.opcode;
    }
    return testing::AssertionSuccess();
  }

  void NotifyInitWaiters(std::function<void()> f = std::function<void()>()) {
    std::unique_lock guard(init_mtx_);
    init_done_ = true;
    if (f) {
      f();
    }
    init_cv_.notify_all();
  }

  virtual testing::AssertionResult HandleInit(const struct fuse_in_header& in_header,
                                              const struct fuse_init_in* init_in) {
    EXPECT_EQ(init_in->flags & want_init_flags_, want_init_flags_);
    OK_OR_RETURN(SendInitResponse(in_header, want_init_flags_));
    NotifyInitWaiters();
    return testing::AssertionSuccess();
  }

  virtual testing::AssertionResult HandleAccess(const std::shared_ptr<Node>& node,
                                                const struct fuse_in_header& in_header,
                                                const struct fuse_access_in* access_in) {
    return WriteAckResponse(in_header);
  }

  virtual testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                                 const struct fuse_in_header& in_header,
                                                 const struct fuse_getattr_in* getattr_in) {
    fuse_attr_out attr_out = {};
    node->PopulateAttr(attr_out);
    return WriteStructResponse(in_header, attr_out);
  }

  virtual testing::AssertionResult HandleSetAttr(const std::shared_ptr<Node>& node,
                                                 const struct fuse_in_header& in_header,
                                                 const struct fuse_setattr_in* setattr_in) {
    if ((setattr_in->valid & FATTR_SIZE) != 0) {
      node->SetSize(setattr_in->size);
    }
    fuse_attr_out attr_out = {};
    node->PopulateAttr(attr_out);
    return WriteStructResponse(in_header, attr_out);
  }

  virtual testing::AssertionResult HandleLookup(const std::shared_ptr<Node>& node,
                                                const struct fuse_in_header& in_header,
                                                const char* name) {
    fuse_entry_out entry_out;
    if (HandleLookupInner(node, in_header, name, entry_out)) {
      return WriteStructResponse(in_header, entry_out);
    }
    return testing::AssertionSuccess();
  }

  virtual testing::AssertionResult HandleMknod(const std::shared_ptr<Node>& dir_node,
                                               const struct fuse_in_header& in_header,
                                               const struct fuse_mknod_in* mknod_in,
                                               const char* name) {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (!dir) {
      return WriteDataFreeResponse(in_header, -ENOTDIR);
    }

    std::shared_ptr<File> node = fs_.AddFileAt(dir, std::string(name));
    fuse_entry_out entry_out;
    node->PopulateEntry(entry_out);
    return WriteStructResponse(in_header, entry_out);
  }

  virtual testing::AssertionResult HandleCreate(const std::shared_ptr<Node>& dir_node,
                                                const struct fuse_in_header& in_header,
                                                const struct fuse_create_in* create_in,
                                                const char* name) {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (!dir) {
      return WriteDataFreeResponse(in_header, -ENOTDIR);
    }

    std::shared_ptr<File> node = fs_.AddFileAt(dir, std::string(name));

    struct response {
      fuse_entry_out entry_out;
      fuse_open_out open_out;
    } response = {};
    node->PopulateEntry(response.entry_out);
    response.open_out.fh = GetNextFileHandle();

    return WriteStructResponse(in_header, response);
  }

  virtual testing::AssertionResult HandleMkdir(const std::shared_ptr<Node>& dir_node,
                                               const struct fuse_in_header& in_header,
                                               const struct fuse_mkdir_in* mkdir_in,
                                               const char* name) {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (!dir) {
      return WriteDataFreeResponse(in_header, -ENOTDIR);
    }

    std::shared_ptr<Directory> node = fs_.AddDirAt(dir, std::string(name));
    fuse_entry_out entry_out;
    node->PopulateEntry(entry_out);
    return WriteStructResponse(in_header, entry_out);
  }

  virtual testing::AssertionResult HandleSymlink(const std::shared_ptr<Node>& dir_node,
                                                 const struct fuse_in_header& in_header,
                                                 const char* name, const char* target) {
    return WriteDataFreeResponse(in_header, -ENOSYS);
  }

  virtual testing::AssertionResult HandleReadlink(const std::shared_ptr<Node>& node,
                                                  const struct fuse_in_header& in_header) {
    const std::shared_ptr sym = std::dynamic_pointer_cast<Symlink>(node);
    if (!sym) {
      return WriteDataFreeResponse(in_header, -EINVAL);
    }
    return WriteDataResponse(in_header, sym->target().data(), sym->target().size());
  }

  virtual testing::AssertionResult HandleStatfs(const std::shared_ptr<Node>& node,
                                                const struct fuse_in_header& in_header) {
    struct fuse_statfs_out statfs_out = {
        .st = {
            .blocks = 1024,
            .bfree = 512,
            .bavail = 512,
            .files = 100,
            .ffree = 50,
            .bsize = 4096,
            .namelen = 255,
            .frsize = 4096,
        },
    };
    return WriteStructResponse(in_header, statfs_out);
  }

  virtual testing::AssertionResult HandleOpen(const std::shared_ptr<Node>& node,
                                              const struct fuse_in_header& in_header,
                                              const struct fuse_open_in* open_in) {
    struct fuse_open_out open_out = {};
    open_out.fh = GetNextFileHandle();
    return WriteStructResponse(in_header, open_out);
  }

  virtual testing::AssertionResult HandleFlush(const std::shared_ptr<Node>& node,
                                               const struct fuse_in_header& in_header,
                                               const struct fuse_flush_in* flush_in) {
    return WriteAckResponse(in_header);
  }

  virtual testing::AssertionResult HandleFsync(const std::shared_ptr<Node>& node,
                                               const struct fuse_in_header& in_header,
                                               const struct fuse_fsync_in* fsync_in) {
    return WriteDataFreeResponse(in_header, -ENOSYS);
  }

  virtual testing::AssertionResult HandleRelease(const std::shared_ptr<Node>& node,
                                                 const struct fuse_in_header& in_header,
                                                 const struct fuse_release_in* release_in) {
    return WriteAckResponse(in_header);
  }

  virtual testing::AssertionResult HandleXAttr(const std::shared_ptr<Node>& node,
                                               const struct fuse_in_header& in_header) {
    return WriteDataFreeResponse(in_header, -ENOSYS);
  }

  virtual testing::AssertionResult HandleGetXAttr(const std::shared_ptr<Node>& node,
                                                  const struct fuse_in_header& in_header,
                                                  const struct fuse_getxattr_in* getxattr_in,
                                                  const char* name) {
    return HandleXAttr(node, in_header);
  }

  virtual testing::AssertionResult HandleSetXAttr(const std::shared_ptr<Node>& node,
                                                  const struct fuse_in_header& in_header,
                                                  const struct fuse_setxattr_in* setxattr_in,
                                                  const char* name, const void* value) {
    return HandleXAttr(node, in_header);
  }

  virtual testing::AssertionResult HandleRemoveXAttr(const std::shared_ptr<Node>& node,
                                                     const struct fuse_in_header& in_header,
                                                     const char* name) {
    return HandleXAttr(node, in_header);
  }

  virtual testing::AssertionResult HandleFallocate(const std::shared_ptr<Node>& node,
                                                   const struct fuse_in_header& in_header,
                                                   const struct fuse_fallocate_in* fallocate_in) {
    return WriteDataFreeResponse(in_header, -ENOSYS);
  }

  virtual testing::AssertionResult HandleLseek(const std::shared_ptr<Node>& node,
                                               const struct fuse_in_header& in_header,
                                               const struct fuse_lseek_in* lseek_in) {
    return WriteDataFreeResponse(in_header, -ENOSYS);
  }

  virtual testing::AssertionResult HandlePoll(const std::shared_ptr<Node>& node,
                                              const struct fuse_in_header& in_header,
                                              const struct fuse_poll_in* poll_in) {
    return WriteDataFreeResponse(in_header, -ENOSYS);
  }

  virtual testing::AssertionResult HandleReaddir(const std::shared_ptr<Node>& node,
                                                 const struct fuse_in_header& in_header,
                                                 const struct fuse_read_in* read_in) {
    return WriteAckResponse(in_header);
  }

  static bool ParseTwoNullTerminatedNames(const char* name, size_t payload_size, const char** first,
                                          const char** second) {
    const size_t name_len = strnlen(name, payload_size);
    if (name_len == payload_size) {
      return false;
    }
    const char* target_name = name + name_len + 1;
    const size_t remaining = payload_size - name_len - 1;
    if (strnlen(target_name, remaining) == remaining) {
      return false;
    }
    *first = name;
    *second = target_name;
    return true;
  }

  virtual testing::AssertionResult HandleRename(const std::shared_ptr<Node>& source_dir_node,
                                                const struct fuse_in_header& in_header,
                                                const struct fuse_rename2_in* rename_in,
                                                const char* name, const char* target_name) {
    const std::shared_ptr source_dir = std::dynamic_pointer_cast<Directory>(source_dir_node);
    if (!source_dir)
      return WriteDataFreeResponse(in_header, -ENOTDIR);

    auto node = fs_.Lookup(rename_in->newdir);
    if (!node)
      return WriteDataFreeResponse(in_header, -EINVAL);

    std::shared_ptr<Directory> target_dir = std::dynamic_pointer_cast<Directory>(node);
    if (!target_dir)
      return WriteDataFreeResponse(in_header, -ENOTDIR);

    if (!fs_.Rename(source_dir, name, target_dir, target_name))
      return WriteDataFreeResponse(in_header, -ENOENT);

    return WriteAckResponse(in_header);
  }

  virtual testing::AssertionResult HandleRmdir(const std::shared_ptr<Node>& dir_node,
                                               const struct fuse_in_header& in_header,
                                               const char* name) {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (!dir)
      return WriteDataFreeResponse(in_header, -ENOTDIR);

    if (dir->RemoveChild(name)) {
      return WriteAckResponse(in_header);
    } else {
      return WriteDataFreeResponse(in_header, -ENOENT);
    }
  }

  virtual testing::AssertionResult HandleForget(const struct fuse_in_header& in_header,
                                                const struct fuse_forget_in* forget_in) {
    return testing::AssertionSuccess();
  }

  virtual testing::AssertionResult HandleBatchForget(
      const struct fuse_in_header& in_header, const struct fuse_batch_forget_in* batch_forget_in,
      const std::vector<fuse_forget_one>& forgets) {
    return testing::AssertionSuccess();
  }

  virtual testing::AssertionResult HandleInterrupt(const struct fuse_in_header& in_header,
                                                   const struct fuse_interrupt_in* interrupt_in) {
    return testing::AssertionSuccess();
  }

  virtual testing::AssertionResult HandleLink(const std::shared_ptr<Node>& dir_node,
                                              const struct fuse_in_header& in_header,
                                              const struct fuse_link_in* link_in,
                                              const char* name) {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (!dir) {
      return WriteDataFreeResponse(in_header, -ENOTDIR);
    }

    auto target_node = fs_.Lookup(link_in->oldnodeid);
    if (!target_node) {
      return WriteDataFreeResponse(in_header, -ENOENT);
    }

    target_node->IncrementNlink();
    dir->AddChild(name, target_node);

    fuse_entry_out entry_out = {};
    target_node->PopulateEntry(entry_out);
    return WriteStructResponse(in_header, entry_out);
  }

  virtual testing::AssertionResult HandleUnlink(const std::shared_ptr<Node>& dir_node,
                                                const struct fuse_in_header& in_header,
                                                const char* name) {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (!dir) {
      return WriteDataFreeResponse(in_header, -ENOTDIR);
    }

    if (auto child = dir->RemoveChild(name)) {
      child->DecrementNlink();
      return WriteAckResponse(in_header);
    } else {
      return WriteDataFreeResponse(in_header, -ENOENT);
    }
  }

  testing::AssertionResult WriteDataFreeResponse(const struct fuse_in_header& in_header,
                                                 int32_t error) {
    fuse_out_header out_header = {
        .len = sizeof(fuse_out_header),
        .error = error,
        .unique = in_header.unique,
    };

    auto data = reinterpret_cast<std::byte*>(&out_header);
    std::vector<std::byte> response(data, data + sizeof(out_header));
    return WriteResponse(response);
  }

  testing::AssertionResult WriteAckResponse(const struct fuse_in_header& in_header) {
    return WriteDataFreeResponse(in_header, /* error= */ 0);
  }

  template <typename Data>
  testing::AssertionResult WriteStructResponse(const struct fuse_in_header& in_header, Data data) {
    struct fuse_out_header out_header = {};
    uint32_t payload_len = sizeof(Data);
    uint32_t response_len = payload_len + sizeof(out_header);
    out_header.len = response_len;
    out_header.unique = in_header.unique;
    std::vector<std::byte> response(response_len);
    memcpy(response.data(), &out_header, sizeof(out_header));
    memcpy(response.data() + sizeof(out_header), &data, sizeof(Data));
    return WriteResponse(response);
  }

  testing::AssertionResult WriteDataResponse(const struct fuse_in_header& in_header,
                                             const void* data, size_t size) {
    struct fuse_out_header out_header = {};
    uint32_t payload_len = static_cast<uint32_t>(size);
    uint32_t response_len = payload_len + static_cast<uint32_t>(sizeof(out_header));
    out_header.len = response_len;
    out_header.unique = in_header.unique;
    std::vector<std::byte> response(response_len);
    memcpy(response.data(), &out_header, sizeof(out_header));
    memcpy(response.data() + sizeof(out_header), data, size);
    return WriteResponse(response);
  }

  testing::AssertionResult WriteResponse(std::vector<std::byte> response) {
    ssize_t actual = HANDLE_EINTR(write(fuse_fd_.get(), response.data(), response.size()));
    if (actual != static_cast<ssize_t>(response.size())) {
      return testing::AssertionFailure()
             << "Failed to write FUSE response: Got " << actual << " Expected " << response.size()
             << ": " << strerror(errno);
    }
    return testing::AssertionSuccess();
  }

  uint64_t GetNextFileHandle() { return next_fh_++; }

 protected:
  bool HandleLookupInner(const std::shared_ptr<Node>& dir_node,
                         const struct fuse_in_header& in_header, const char* name,
                         fuse_entry_out& entry_out) {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (!dir) {
      EXPECT_TRUE(WriteDataFreeResponse(in_header, -ENOENT));
      return false;
    }

    std::shared_ptr<Node> node = dir->Lookup(name);
    if (!node) {
      EXPECT_TRUE(WriteDataFreeResponse(in_header, -ENOENT));
      return false;
    }

    node->PopulateEntry(entry_out);
    return true;
  }

 private:
  testing::AssertionResult ReadRequest(std::vector<std::byte>* request) {
    // There doesn't seem to be a good value to use for the max request size. We just pick
    // something large that works for our cases.
    const size_t kMaxRequestSize = 64ul * FUSE_MIN_READ_BUFFER;
    request->resize(kMaxRequestSize);
    ssize_t actual = HANDLE_EINTR(read(fuse_fd_.get(), request->data(), request->size()));
    if (actual == -1) {
      return testing::AssertionFailure() << "Failed to read FUSE request: " << strerror(errno);
    }
    request->resize(actual);
    return testing::AssertionSuccess();
  }

  testing::AssertionResult OpenFuseDevice() {
    fuse_fd_ = fbl::unique_fd(open("/dev/fuse", O_RDWR));
    if (!fuse_fd_.is_valid()) {
      return testing::AssertionFailure() << "Failed to open /dev/fuse: " << strerror(errno);
    }
    return testing::AssertionSuccess();
  }

  fbl::unique_fd fuse_fd_;
  uint64_t next_fh_ = 1;

  fbl::unique_fd interrupt_pipe_read_;
  fbl::unique_fd interrupt_pipe_write_;

  std::mutex init_mtx_;
  std::condition_variable init_cv_;
  bool init_done_ = false;

  uint32_t want_init_flags_;
  uint32_t init_flags2_ = 0;
  std::atomic<uint32_t> kernel_init_flags_ = 0;
  std::atomic<uint32_t> negotiated_init_flags_ = 0;

  FileSystem fs_;

  virtual testing::AssertionResult HandleRead(std::shared_ptr<Node> node,
                                              const struct fuse_in_header& in_header,
                                              const struct fuse_read_in* read_in) {
    return WriteDataFreeResponse(in_header, -ENOTSUP);
  }

  virtual testing::AssertionResult HandleWrite(std::shared_ptr<Node> node,
                                               const struct fuse_in_header& in_header,
                                               const struct fuse_write_in* write_in,
                                               const void* buffer) {
    return WriteDataFreeResponse(in_header, -ENOTSUP);
  }
};

class FuseServerTest : public ::testing::Test {
 public:
  void SetUp() override {
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Not running with sysadmin capabilities, skipping suite.";
    }
  }

  void TearDown() override {
    // If we never mounted, then there's no cleanup to be done.
    if (!mount_dir_) {
      return;
    }

    // Tear down and join the server thread, which will flush any pending requests and responses.
    server_->Stop();
    server_thread_.join();

    // Finally, we can gracefully unmount the FUSE server.
    if (umount2(mount_dir_->path().c_str(), MNT_DETACH) != 0) {
      FAIL() << "Unable to umount: " << strerror(errno);
    }
    mount_dir_.reset();
  }

 protected:
  std::string GetMountDir() { return mount_dir_->path(); }

  testing::AssertionResult Mount(std::shared_ptr<FuseServer> server, uint64_t mount_flags = 0,
                                 const std::string& extra_mount_options = "") {
    test_helper::ScopedTempDir mount_dir;
    if (mount_dir.path().empty()) {
      return testing::AssertionFailure()
             << "Unable to create temporary directory: " << strerror(errno);
    }

    OK_OR_RETURN(server->Mount(mount_dir.path(), mount_flags, extra_mount_options));
    mount_dir_ = std::move(mount_dir);
    server_ = std::move(server);

    server_thread_ = std::thread([this] {
      while (server_->ServeOnce()) {
      }
    });

    return testing::AssertionSuccess();
  }

  template <typename ServerT, typename ConfigureFn>
  std::shared_ptr<ServerT> CreateAndMountPassthrough(ConfigureFn&& configure,
                                                     unsigned long mount_flags = 0) {
    auto server = std::make_shared<ServerT>();
    configure(*server);
    if (::testing::Test::HasFatalFailure()) {
      return nullptr;
    }
    auto res = Mount(server, mount_flags);
    if (!res) {
      ADD_FAILURE() << res.message();
      return nullptr;
    }
    server->WaitForInit();
    if (!server->kernel_supports_passthrough()) {
      if (test_helper::IsStarnix()) {
        ADD_FAILURE() << "FUSE passthrough is not supported by Starnix";
      } else {
        [] { GTEST_SKIP() << "FUSE passthrough is not supported by the kernel"; }();
      }
      return nullptr;
    }
    return server;
  }

 private:
  std::optional<test_helper::ScopedTempDir> mount_dir_;
  std::shared_ptr<FuseServer> server_;
  std::thread server_thread_;
};

TEST_F(FuseTest, ReadWriteUnMountedDevFuse) {
  fbl::unique_fd fuse_fd(open("/dev/fuse", O_RDWR));
  ASSERT_TRUE(fuse_fd.is_valid());
  char buffer[1024];
  ASSERT_EQ(read(fuse_fd.get(), buffer, 1024), -1);
  ASSERT_EQ(errno, EPERM);
  ASSERT_EQ(write(fuse_fd.get(), buffer, 1024), -1);
  ASSERT_EQ(errno, EPERM);
}

TEST_F(FuseTest, Mount) { ASSERT_TRUE(Mount()); }

TEST_F(FuseTest, Stats) {
  ASSERT_TRUE(Mount());
  std::string mounted_witness = GetMountDir() + "/witness";
  std::string original_witness = base_dir_->path() + "/lower/witness";
  fbl::unique_fd fd(open(mounted_witness.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid());
  struct stat mounted_stats;
  ASSERT_EQ(fstat(fd.get(), &mounted_stats), 0);
  fd = fbl::unique_fd(open(original_witness.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid());
  struct stat original_stats;
  ASSERT_EQ(fstat(fd.get(), &original_stats), 0);
  fd.reset();

  // Check that the stat of the mounted file are the same as the origin one,
  // except for the fs id.
  ASSERT_NE(mounted_stats.st_dev, original_stats.st_dev);
  // Clobber st_dev and check the rest of the data is the same.
  mounted_stats.st_dev = 0;
  original_stats.st_dev = 0;
  ASSERT_EQ(memcmp(&mounted_stats, &original_stats, sizeof(struct stat)), 0);
}

TEST_F(FuseTest, Read) {
  ASSERT_TRUE(Mount());
  std::string mounted_witness = GetMountDir() + "/witness";
  fbl::unique_fd fd(open(mounted_witness.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid());
  char buffer[100];
  ASSERT_EQ(read(fd.get(), buffer, 100), 6);
  ASSERT_EQ(strncmp(buffer, "hello\n", 6), 0);
}

TEST_F(FuseTest, NoFile) {
  ASSERT_TRUE(Mount());
  std::string mounted_witness = GetMountDir() + "/unexistent";
  fbl::unique_fd fd(open(mounted_witness.c_str(), O_RDONLY));
  ASSERT_FALSE(fd.is_valid());
  ASSERT_EQ(errno, ENOENT);
}

TEST_F(FuseTest, Mknod) {
  ASSERT_TRUE(Mount());
  std::string filename = GetMountDir() + "/file";
  fbl::unique_fd fd(open(filename.c_str(), O_WRONLY | O_CREAT));
  ASSERT_TRUE(fd.is_valid());
}

TEST_F(FuseTest, Write) {
  ASSERT_TRUE(Mount());
  std::string filename = GetMountDir() + "/file";
  fbl::unique_fd fd(open(filename.c_str(), O_WRONLY | O_CREAT));
  ASSERT_TRUE(fd.is_valid());
  EXPECT_EQ(write(fd.get(), "hello\n", 6), 6);
}

TEST_F(FuseTest, HugeWrite) {
  constexpr ssize_t kSize = 1024 * 1024;
  ASSERT_TRUE(Mount());
  std::string filename = GetMountDir() + "/file";
  fbl::unique_fd fd(open(filename.c_str(), O_WRONLY | O_CREAT));
  ASSERT_TRUE(fd.is_valid());
  auto data = std::make_unique<char[]>(kSize);
  memset(data.get(), 0, kSize);
  ssize_t write_result = write(fd.get(), data.get(), kSize);
  ASSERT_GT(write_result, 0);
  ASSERT_LE(write_result, kSize);
}

TEST_F(FuseTest, WriteAppend) {
  ASSERT_TRUE(Mount());
  std::string filename = GetMountDir() + "/file";
  fbl::unique_fd fd(open(filename.c_str(), O_WRONLY | O_CREAT | O_APPEND));
  ASSERT_TRUE(fd.is_valid());
  EXPECT_EQ(write(fd.get(), "hello\n", 6), 6);
  fd.reset(open(filename.c_str(), O_WRONLY | O_APPEND));
  ASSERT_TRUE(fd.is_valid());
  EXPECT_EQ(write(fd.get(), "hello\n", 6), 6);
  EXPECT_EQ(write(fd.get(), "hello\n", 6), 6);

  fd.reset(open(filename.c_str(), O_RDONLY));
  char buffer[1024];
  EXPECT_EQ(read(fd.get(), buffer, 1024), 18);
  EXPECT_EQ(strncmp(buffer, "hello\nhello\nhello\n", 18), 0);
}

TEST_F(FuseTest, Statfs) {
  ASSERT_TRUE(Mount());
  struct statfs stats;
  ASSERT_EQ(statfs((GetMountDir() + "/witness").c_str(), &stats), 0);
  ASSERT_EQ(stats.f_type, FUSE_SUPER_MAGIC);
}

TEST_F(FuseTest, Seek) {
  ASSERT_TRUE(Mount());
  fbl::unique_fd fd(open((GetMountDir() + "/witness").c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid());
  char buffer[100];
  ASSERT_EQ(read(fd.get(), buffer, 100), 6);
  ASSERT_EQ(strncmp(buffer, "hello\n", 6), 0);
  ASSERT_EQ(lseek(fd.get(), 0, SEEK_CUR), 6);
  ASSERT_EQ(lseek(fd.get(), -5, SEEK_END), 1);
  ASSERT_EQ(read(fd.get(), buffer, 100), 5);
  ASSERT_EQ(strncmp(buffer, "ello\n", 5), 0);

  ASSERT_EQ(lseek(fd.get(), 1, SEEK_DATA), 1);
  ASSERT_EQ(lseek(fd.get(), 7, SEEK_DATA), -1);
  ASSERT_EQ(errno, ENXIO);
  ASSERT_EQ(lseek(fd.get(), 0, SEEK_HOLE), 6);
  ASSERT_EQ(lseek(fd.get(), 7, SEEK_HOLE), -1);
  ASSERT_EQ(errno, ENXIO);
}

TEST_F(FuseTest, Poll) {
  ASSERT_TRUE(Mount());
  fbl::unique_fd fd(open((GetMountDir() + "/witness").c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid());
  struct pollfd poll_struct;
  poll_struct.fd = fd.get();
  poll_struct.events = -1;
  ASSERT_EQ(poll(&poll_struct, 1, 0), 1);
  ASSERT_EQ(poll_struct.revents, POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM);
}

TEST_F(FuseTest, Mkdir) {
  ASSERT_TRUE(Mount());
  std::string dirname = GetMountDir() + "/dir";
  ASSERT_EQ(open(dirname.c_str(), O_RDONLY), -1);
  ASSERT_EQ(mkdir(dirname.c_str(), 0777), 0);
  fbl::unique_fd fd(open(dirname.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid());
  struct stat stats;
  ASSERT_EQ(fstat(fd.get(), &stats), 0);
  ASSERT_TRUE(S_ISDIR(stats.st_mode));
}

TEST_F(FuseTest, Symlink) {
  ASSERT_TRUE(Mount());
  std::string witness = GetMountDir() + "/witness";
  std::string link = GetMountDir() + "/symlink";
  ASSERT_EQ(symlink(witness.c_str(), link.c_str()), 0);
  struct stat stats;
  ASSERT_EQ(lstat(link.c_str(), &stats), 0);
  ASSERT_TRUE(S_ISLNK(stats.st_mode));
  std::vector<char> buffer;
  buffer.resize(100);
  ASSERT_EQ(readlink(link.c_str(), &buffer[0], buffer.size()),
            static_cast<ssize_t>(witness.size()));
  buffer.resize(witness.size());
  ASSERT_EQ(memcmp(&buffer[0], &witness[0], witness.size()), 0);
}

TEST_F(FuseTest, Link) {
  ASSERT_TRUE(Mount());
  std::string witness = GetMountDir() + "/witness";
  std::string linkname = GetMountDir() + "/link";
  ASSERT_EQ(link(witness.c_str(), linkname.c_str()), 0);
  struct stat stats;
  ASSERT_EQ(lstat(linkname.c_str(), &stats), 0);
  ASSERT_TRUE(S_ISREG(stats.st_mode));
  ino_t ino = stats.st_ino;
  ASSERT_EQ(lstat(witness.c_str(), &stats), 0);
  ASSERT_EQ(ino, stats.st_ino);
}

TEST_F(FuseTest, Unlink) {
  ASSERT_TRUE(Mount());
  std::string witness = GetMountDir() + "/witness";
  ASSERT_TRUE(fbl::unique_fd(open(witness.c_str(), O_RDONLY)).is_valid());
  ASSERT_EQ(unlink(witness.c_str()), 0) << strerror(errno);
  ASSERT_FALSE(fbl::unique_fd(open(witness.c_str(), O_RDONLY)).is_valid());
}

TEST_F(FuseTest, Truncate) {
  ASSERT_TRUE(Mount());
  std::string file = GetMountDir() + "/file";
  fbl::unique_fd fd(open(file.c_str(), O_WRONLY | O_CREAT));
  ASSERT_TRUE(fd.is_valid());
  ASSERT_EQ(write(fd.get(), "hello", 5), 5);
  fd.reset();
  ASSERT_EQ(truncate(file.c_str(), 2), 0);
  fd = fbl::unique_fd(open(file.c_str(), O_RDONLY));
  char buffer[10];
  ASSERT_EQ(read(fd.get(), buffer, 10), 2);
}

TEST_F(FuseTest, Readdir) {
  // Create enough file to ensure more than one call to the fuse operation is
  // needed to read the full content of a directory. Experimentally, the libc
  // creates a buffer of 32k bytes when the user calls readdir.
  const size_t kFileCount = (32768 / (sizeof(struct fuse_dirent) + 6)) + 1;
  ASSERT_TRUE(Mount());
  std::string root = GetMountDir();
  for (size_t i = 0; i < kFileCount; ++i) {
    std::string value = std::to_string(i / 2);
    if (i % 2 == 0) {
      ASSERT_EQ(mkdir((root + "/dir_" + value).c_str(), 0777), 0);
    } else {
      fbl::unique_fd fd(open((root + "/file" + value).c_str(), O_WRONLY | O_CREAT));
      ASSERT_TRUE(fd.is_valid());
    }
  }

  std::map<std::string, struct dirent> files;
  DIR* dir = opendir(root.c_str());
  ASSERT_TRUE(dir);
  while (struct dirent* entry = readdir(dir)) {
    std::string name = entry->d_name;
    files[name] = *entry;
  }
  closedir(dir);
  ASSERT_EQ(files.size(), 2u + kFileCount);
  ASSERT_NE(files.find("witness"), files.end());
  ASSERT_NE(files.find("."), files.end());
  // fuse-overlayfs doesn't contain .. on root
  ASSERT_EQ(files.find(".."), files.end());

  files.clear();
  std::string dir1 = GetMountDir() + "/dir_0";
  dir = opendir(dir1.c_str());
  ASSERT_TRUE(dir);
  while (struct dirent* entry = readdir(dir)) {
    std::string name = entry->d_name;
    files[name] = *entry;
  }
  closedir(dir);
  ASSERT_EQ(files.size(), 2u);
  ASSERT_NE(files.find("."), files.end());
  ASSERT_NE(files.find(".."), files.end());
}

TEST_F(FuseTest, Getdents) {
  ASSERT_TRUE(Mount());
  std::string root = GetMountDir();
  fbl::unique_fd fd(open(root.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid());
  char buffer[4096];
  ASSERT_GT(syscall(SYS_getdents64, fd.get(), buffer, 4096), 0);
}

TEST_F(FuseTest, XAttr) {
  const char attribute_name[] = "user.comment\0";
  ASSERT_TRUE(Mount());

  std::string filename = GetMountDir() + "/file";
  fbl::unique_fd fd(open(filename.c_str(), O_RDWR | O_CREAT));
  ASSERT_TRUE(fd.is_valid());

  ASSERT_EQ(fgetxattr(fd.get(), attribute_name, nullptr, 0), -1);
  ASSERT_EQ(errno, ENODATA);
  ASSERT_EQ(fsetxattr(fd.get(), attribute_name, "hello", 5, XATTR_CREATE), 0);
  ASSERT_EQ(fgetxattr(fd.get(), attribute_name, nullptr, 1), -1);
  ASSERT_EQ(errno, ERANGE);
  ASSERT_EQ(fgetxattr(fd.get(), attribute_name, nullptr, 0), 5);
  char buffer[5];
  ASSERT_EQ(fgetxattr(fd.get(), attribute_name, buffer, 5), 5);
  ASSERT_EQ(memcmp(buffer, "hello", 5), 0);

  ssize_t list_size = flistxattr(fd.get(), nullptr, 0);
  ASSERT_GE(list_size, 0);
  std::vector<char> list(list_size);
  ASSERT_EQ(flistxattr(fd.get(), list.data(), list_size), list_size);
  ASSERT_EQ(list[list_size - 1], '\0');
  std::set<std::string> attributes;
  ssize_t index = 0;
  while (index < list_size) {
    std::string content = std::string(&list[index]);
    attributes.insert(content);
    index += content.size() + 1;
  }
  ASSERT_NE(attributes.find(attribute_name), attributes.end());

  ASSERT_EQ(fremovexattr(fd.get(), attribute_name), 0);
  ASSERT_EQ(fgetxattr(fd.get(), attribute_name, nullptr, 0), -1);
  ASSERT_EQ(errno, ENODATA);
}

TEST_F(FuseTest, Rename) {
  ASSERT_TRUE(Mount());
  std::string file = GetMountDir() + "/file";
  fbl::unique_fd fd(open(file.c_str(), O_WRONLY | O_CREAT));
  ASSERT_TRUE(fd.is_valid());

  std::string dir = GetMountDir() + "/dir";
  ASSERT_EQ(mkdir(dir.c_str(), 0777), 0);

  std::string new_path = dir + "/new_name";
  EXPECT_EQ(rename(file.c_str(), new_path.c_str()), 0);

  struct stat stat_buf;

  EXPECT_EQ(stat(file.c_str(), &stat_buf), -1);
  EXPECT_EQ(errno, ENOENT);

  EXPECT_EQ(stat(new_path.c_str(), &stat_buf), 0);
}

TEST_F(FuseTest, Rmdir) {
  // Validate removal of empty dir
  ASSERT_TRUE(Mount());
  std::string dir = GetMountDir() + "/dir";
  ASSERT_EQ(mkdir(dir.c_str(), 0777), 0);
  EXPECT_EQ(rmdir(dir.c_str()), 0) << strerror(errno);

  // Validate failure of non-empty dir
  ASSERT_EQ(mkdir(dir.c_str(), 0777), 0);
  std::string file_path = dir + "/new_name";
  fbl::unique_fd fd(open(file_path.c_str(), O_WRONLY | O_CREAT));
  ASSERT_TRUE(fd.is_valid());
  ASSERT_NE(rmdir(dir.c_str()), 0);
}

// Linux FUSE `fd=` mount option accepts a single leading `'+'` and rejects double `'+'` with
// EINVAL.
TEST_F(FuseServerTest, MountAcceptsLeadingPlusFd) {
  test_helper::ScopedTempDir temp_dir;
  std::string mount_dir = temp_dir.path() + "/mnt";
  ASSERT_THAT(mkdir(mount_dir.c_str(), 0700), SyscallSucceeds());

  fbl::unique_fd fuse_fd(open("/dev/fuse", O_RDWR | O_CLOEXEC));
  if (!test_helper::IsStarnix() && !fuse_fd.is_valid() && (errno == ENOENT || errno == ENODEV)) {
    GTEST_SKIP() << "/dev/fuse is not available";
  }
  ASSERT_TRUE(fuse_fd.is_valid()) << strerror(errno);

  struct stat stat_buffer = {};
  ASSERT_THAT(stat(mount_dir.c_str(), &stat_buffer), SyscallSucceeds());

  std::string invalid_options =
      fxl::StringPrintf("fd=++%i,rootmode=%o,user_id=%u,group_id=%u", fuse_fd.get(),
                        stat_buffer.st_mode & S_IFMT, getuid(), getgid());
  ASSERT_THAT(mount("fuse", mount_dir.c_str(), "fuse", 0, invalid_options.c_str()),
              SyscallFailsWithErrno(EINVAL));

  std::string valid_options =
      fxl::StringPrintf("fd=+%i,rootmode=%o,user_id=%u,group_id=%u", fuse_fd.get(),
                        stat_buffer.st_mode & S_IFMT, getuid(), getgid());
  ASSERT_THAT(mount("fuse", mount_dir.c_str(), "fuse", 0, valid_options.c_str()),
              SyscallSucceeds());
  auto cleanup = fit::defer([&] { umount2(mount_dir.c_str(), MNT_DETACH); });

  std::thread trigger_thread([&] {
    struct stat st = {};
    stat((mount_dir + "/probe").c_str(), &st);
  });
  auto join_trigger = fit::defer([&] {
    fuse_fd.reset();
    if (trigger_thread.joinable()) {
      trigger_thread.join();
    }
  });

  std::vector<uint8_t> req_buf(FUSE_MIN_READ_BUFFER * 2);
  ssize_t read_len = HANDLE_EINTR(read(fuse_fd.get(), req_buf.data(), req_buf.size()));
  ASSERT_THAT(read_len, SyscallSucceeds());
  ASSERT_GE(read_len, static_cast<ssize_t>(sizeof(fuse_in_header) + sizeof(fuse_init_in)));

  fuse_in_header in_header = {};
  memcpy(&in_header, req_buf.data(), sizeof(in_header));
  EXPECT_EQ(in_header.opcode, static_cast<uint32_t>(FUSE_INIT));
}

TEST_F(FuseServerTest, ShortReadAndMalformedWriteErrorPreserveQueue) {
  test_helper::ScopedTempDir temp_dir;
  std::string mount_dir = temp_dir.path() + "/mnt";
  ASSERT_EQ(mkdir(mount_dir.c_str(), 0700), 0) << strerror(errno);

  fbl::unique_fd fuse_fd(open("/dev/fuse", O_RDWR | O_CLOEXEC));
  if (!fuse_fd.is_valid() && (errno == ENOENT || errno == ENODEV)) {
    GTEST_SKIP() << "/dev/fuse is not available";
  }
  ASSERT_TRUE(fuse_fd.is_valid()) << strerror(errno);

  struct stat stat_buffer = {};
  ASSERT_EQ(stat(mount_dir.c_str(), &stat_buffer), 0) << strerror(errno);
  std::string options = fxl::StringPrintf("fd=%i,rootmode=%o,user_id=%u,group_id=%u", fuse_fd.get(),
                                          stat_buffer.st_mode & S_IFMT, getuid(), getgid());
  ASSERT_EQ(mount("fuse", mount_dir.c_str(), "fuse", 0, options.c_str()), 0) << strerror(errno);
  auto cleanup = fit::defer([&]() { umount2(mount_dir.c_str(), MNT_DETACH); });

  // Trigger a lookup on a background thread in case the kernel defers queueing FUSE_INIT until
  // the first filesystem access.
  std::thread trigger_thread([&]() {
    struct stat st = {};
    stat((mount_dir + "/probe").c_str(), &st);
  });
  auto join_trigger = fit::defer([&]() {
    fuse_fd.reset();
    if (trigger_thread.joinable()) {
      trigger_thread.join();
    }
  });

  struct pollfd pfd = {.fd = fuse_fd.get(), .events = POLLIN, .revents = 0};
  ASSERT_EQ(HANDLE_EINTR(poll(&pfd, 1, 5000)), 1) << strerror(errno);
  ASSERT_NE(pfd.revents & POLLIN, 0);

  // Reading into a buffer smaller than the queued FUSE message must fail with EINVAL without
  // dropping the queued FUSE_INIT request.
  uint8_t short_buf[4] = {};
  EXPECT_EQ(read(fuse_fd.get(), short_buf, sizeof(short_buf)), -1);
  EXPECT_EQ(errno, EINVAL);

  uint8_t header_only_buf[sizeof(fuse_in_header)] = {};
  EXPECT_EQ(read(fuse_fd.get(), header_only_buf, sizeof(header_only_buf)), -1);
  EXPECT_EQ(errno, EINVAL);

  // Reading with a sufficiently sized buffer must still receive FUSE_INIT.
  std::vector<uint8_t> req_buf(FUSE_MIN_READ_BUFFER * 2);
  ssize_t read_len = read(fuse_fd.get(), req_buf.data(), req_buf.size());
  ASSERT_GE(read_len, static_cast<ssize_t>(sizeof(fuse_in_header) + sizeof(fuse_init_in)))
      << strerror(errno);

  fuse_in_header in_header = {};
  memcpy(&in_header, req_buf.data(), sizeof(in_header));
  ASSERT_EQ(in_header.opcode, static_cast<uint32_t>(FUSE_INIT));

  // Malformed error codes (INT32_MIN causing negation overflow, <= -1000, or positive error
  // values) must be rejected with EINVAL without consuming the in-flight FUSE_INIT operation.
  fuse_out_header min_err_reply = {
      .len = sizeof(fuse_out_header),
      .error = std::numeric_limits<int32_t>::min(),
      .unique = in_header.unique,
  };
  EXPECT_EQ(write(fuse_fd.get(), &min_err_reply, sizeof(min_err_reply)), -1);
  EXPECT_EQ(errno, EINVAL);

  fuse_out_header out_of_range_err_reply = {
      .len = sizeof(fuse_out_header),
      .error = -1000,
      .unique = in_header.unique,
  };
  EXPECT_EQ(write(fuse_fd.get(), &out_of_range_err_reply, sizeof(out_of_range_err_reply)), -1);
  EXPECT_EQ(errno, EINVAL);

  fuse_out_header pos_err_reply = {
      .len = sizeof(fuse_out_header),
      .error = 1,
      .unique = in_header.unique,
  };
  EXPECT_EQ(write(fuse_fd.get(), &pos_err_reply, sizeof(pos_err_reply)), -1);
  EXPECT_EQ(errno, EINVAL);

  // A valid FUSE_INIT response for the same unique ID must still succeed.
  struct {
    fuse_out_header header;
    fuse_init_out init_out;
  } valid_reply = {
      .header = {
          .len = sizeof(valid_reply),
          .error = 0,
          .unique = in_header.unique,
      },
      .init_out = {
          .major = FUSE_KERNEL_VERSION,
          .minor = FUSE_KERNEL_MINOR_VERSION,
      },
  };
  EXPECT_EQ(write(fuse_fd.get(), &valid_reply, sizeof(valid_reply)),
            static_cast<ssize_t>(sizeof(valid_reply)))
      << strerror(errno);
}

TEST_F(FuseServerTest, NoReqsUntilInitResponse) {
  class NoReqsUntilInitResponseServer : public FuseServer {
   public:
    fuse_in_header WaitForInitAndReturnRequestHeader() {
      return WaitForInit(std::function<fuse_in_header()>([&]() { return init_hdr_; }));
    }

   protected:
    testing::AssertionResult HandleInit(const struct fuse_in_header& in_header,
                                        const struct fuse_init_in* init_in) {
      // Don't actually complete the request, just store the init request's header so
      // that we can respond to it later.
      NotifyInitWaiters([&]() { init_hdr_ = in_header; });
      return testing::AssertionSuccess();
    }

   private:
    fuse_in_header init_hdr_;
  };

  std::shared_ptr<NoReqsUntilInitResponseServer> server(new NoReqsUntilInitResponseServer());
  ASSERT_TRUE(server->fs().AddFileAtRoot("file"));
  ASSERT_TRUE(Mount(server));
  const fuse_in_header init_hdr = server->WaitForInitAndReturnRequestHeader();

  // Create a new thread to perform a request against the FUSE server.
  std::atomic_bool access_done = false;
  std::thread thrd([&]() {
    std::string filename = GetMountDir() + "/file";
    EXPECT_EQ(access(filename.c_str(), R_OK), 0) << strerror(errno);
    access_done = true;
  });
  // Make sure that the request is not completed.
  sleep(1);
  EXPECT_FALSE(access_done);

  // Send our (delayed) response to the FUSE_INIT request and make sure that the
  // access request is now completed.
  ASSERT_TRUE(server->SendInitResponse(init_hdr, 0));
  thrd.join();
  EXPECT_TRUE(access_done);
}

TEST_F(FuseServerTest, OpenAndClose) {
  class AsyncReleaseServer : public FuseServer {
   public:
    bool flush_called() const { return flush_called_.load(std::memory_order_relaxed); }

    bool forget_called() {
      std::lock_guard guard(mtx_);
      return forget_called_;
    }

    fuse_in_header WaitForRelease() {
      std::unique_lock guard(mtx_);
      cv_.wait(guard, [&]() { return release_hdr_.has_value(); });
      return *release_hdr_;
    }

    void WaitForForget() {
      std::unique_lock guard(mtx_);
      cv_.wait(guard, [&]() { return forget_called_; });
    }

    testing::AssertionResult CompleteRelease(const fuse_in_header& in_header) {
      return WriteAckResponse(in_header);
    }

   protected:
    testing::AssertionResult HandleFlush(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_flush_in* flush_in) override {
      flush_called_.store(true, std::memory_order_relaxed);
      return WriteAckResponse(in_header);
    }

    testing::AssertionResult HandleRelease(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_release_in* release_in) override {
      // Defer replying to FUSE_RELEASE until after close() has returned on the
      // client thread to verify that FUSE_RELEASE is dispatched asynchronously.
      std::lock_guard guard(mtx_);
      release_hdr_ = in_header;
      cv_.notify_all();
      return testing::AssertionSuccess();
    }

    testing::AssertionResult HandleForget(const struct fuse_in_header& in_header,
                                          const struct fuse_forget_in* forget_in) override {
      std::lock_guard guard(mtx_);
      forget_called_ = true;
      cv_.notify_all();
      return testing::AssertionSuccess();
    }

   private:
    std::atomic<bool> flush_called_ = false;
    std::mutex mtx_;
    std::condition_variable cv_;
    std::optional<fuse_in_header> release_hdr_;
    bool forget_called_ = false;
  };

  auto server = std::make_shared<AsyncReleaseServer>();
  ASSERT_TRUE(server->fs().AddFileAtRoot("file"));
  ASSERT_TRUE(Mount(server));

  std::string filename = GetMountDir() + "/file";
  fbl::unique_fd fd(open(filename.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  ASSERT_THAT(unlink(filename.c_str()), SyscallSucceeds());
  ASSERT_THAT(close(fd.release()), SyscallSucceeds());
  EXPECT_TRUE(server->flush_called());

  fuse_in_header release_hdr = server->WaitForRelease();
  // Drain the FUSE queue with a synchronous getattr on the mount root and
  // verify that FUSE_FORGET is not queued before FUSE_RELEASE completes.
  struct stat s;
  ASSERT_THAT(stat(GetMountDir().c_str(), &s), SyscallSucceeds());
  EXPECT_FALSE(server->forget_called());

  ASSERT_TRUE(server->CompleteRelease(release_hdr));
  server->WaitForForget();
}

TEST_F(FuseServerTest, HeaderLengthUnderflow) {
  class HeaderLengthUnderflowServer : public FuseServer {
    testing::AssertionResult HandleAccess(const std::shared_ptr<Node>& node,
                                          const struct fuse_in_header& in_header,
                                          const struct fuse_access_in* access_in) override {
      uint32_t response_len = sizeof(struct fuse_out_header);
      std::vector<std::byte> response;
      response.resize(response_len);
      struct fuse_out_header* out_header =
          reinterpret_cast<struct fuse_out_header*>(response.data());
      out_header->len = 0;
      out_header->unique = in_header.unique;
      return WriteResponse(response);
    }
  };

  std::shared_ptr<HeaderLengthUnderflowServer> server(new HeaderLengthUnderflowServer());
  server->fs().AddFileAtRoot("file");
  ASSERT_TRUE(Mount(server));

  std::string filename = GetMountDir() + "/file";
  fbl::unique_fd fd(open(filename.c_str(), O_RDWR | O_CREAT));
  ASSERT_TRUE(fd.is_valid());
  fd.reset();
}

TEST_F(FuseServerTest, OverlongHeaderLength) {
  class OverlongHeaderLengthServer : public FuseServer {
    testing::AssertionResult HandleOpen(const std::shared_ptr<Node>& node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_open_in* open_in) override {
      const uint32_t kBogusHeaderLengthAddition = 1024;

      struct fuse_open_out open_out = {};
      open_out.fh = GetNextFileHandle();

      struct fuse_out_header out_header = {};
      uint32_t payload_len = sizeof(open_out);
      uint32_t response_len = payload_len + sizeof(out_header);
      std::vector<std::byte> response(response_len);
      out_header.unique = in_header.unique;

      // Test an length longer than what we wil write.
      out_header.len = response_len + kBogusHeaderLengthAddition;
      memcpy(response.data(), &out_header, sizeof(out_header));
      memcpy(response.data() + sizeof(out_header), &open_out, sizeof(open_out));
      EXPECT_FALSE(WriteResponse(response));

      // Test the right length.
      out_header.len -= kBogusHeaderLengthAddition;
      memcpy(response.data(), &out_header, sizeof(out_header));
      EXPECT_TRUE(WriteResponse(response));

      return testing::AssertionSuccess();
    }
  };

  std::shared_ptr<OverlongHeaderLengthServer> server(new OverlongHeaderLengthServer());
  server->fs().AddFileAtRoot("file");
  ASSERT_TRUE(Mount(server));

  std::string filename = GetMountDir() + "/file";
  fbl::unique_fd fd(open(filename.c_str(), O_RDWR | O_CREAT));
  ASSERT_TRUE(fd.is_valid());
  fd.reset();
}

TEST_F(FuseServerTest, RevalidateEnoent) {
  auto server = std::make_shared<FuseServer>();
  ASSERT_TRUE(Mount(server));

  std::string file = GetMountDir() + "/file";
  {
    fbl::unique_fd fd(open(file.c_str(), O_WRONLY | O_CREAT));
    ASSERT_TRUE(fd.is_valid());
  }

  server->fs().RootDir()->RemoveChild("file");

  // We removed `file` from behind Starnix's back; we should be able to recreate the file.  Starnix
  // should try and revalidate the file which will result in ENOENT, which should cause it to loop
  // around.
  {
    fbl::unique_fd fd(open(file.c_str(), O_WRONLY | O_CREAT | O_EXCL));
    ASSERT_TRUE(fd.is_valid());
  }
}

// Run the checks in a separate thread where we drop the capabilities which bypasses discretionary
// file permission checks. See capabilities(7).
template <typename F>
void InThreadWithoutCapDacOverride(F f) {
  std::thread thrd([&]() {
    test_helper::UnsetCapability(CAP_DAC_OVERRIDE);
    test_helper::UnsetCapability(CAP_DAC_READ_SEARCH);

    f();
  });
  thrd.join();
}

struct BypassAccessTestCase {
  uint32_t want_init_flags;
  int access_reply;
  uint64_t max_access_count;
  const char* extra_mount_options = "";
};

class CountingFuseServer : public FuseServer {
 public:
  CountingFuseServer(uint32_t want_init_flags, int access_reply)
      : FuseServer(want_init_flags), access_reply_(access_reply) {}

  uint64_t LookupCount() { return calls_to_lookup_.load(std::memory_order_relaxed); }
  uint64_t AccessCount() { return calls_to_access_.load(std::memory_order_relaxed); }
  uint64_t NonRootGetAttrCount() {
    return calls_to_non_root_getattr_.load(std::memory_order_relaxed);
  }
  uint64_t XAttrCount() { return calls_to_xattr_.load(std::memory_order_relaxed); }

 protected:
  testing::AssertionResult HandleLookup(const std::shared_ptr<Node>& node,
                                        const struct fuse_in_header& in_header,
                                        const char* name) override {
    calls_to_lookup_.fetch_add(1, std::memory_order_relaxed);
    return FuseServer::HandleLookup(node, in_header, name);
  }

  testing::AssertionResult HandleAccess(const std::shared_ptr<Node>& node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_access_in* access_in) override {
    calls_to_access_.fetch_add(1, std::memory_order_relaxed);
    return WriteDataFreeResponse(in_header, access_reply_);
  }

  testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_getattr_in* getattr_in) override {
    if (in_header.nodeid != FUSE_ROOT_ID) {
      calls_to_non_root_getattr_.fetch_add(1, std::memory_order_relaxed);
    }
    return FuseServer::HandleGetAttr(node, in_header, getattr_in);
  }

  testing::AssertionResult HandleXAttr(const std::shared_ptr<Node>& node,
                                       const struct fuse_in_header& in_header) override {
    calls_to_xattr_.fetch_add(1, std::memory_order_relaxed);
    return FuseServer::HandleXAttr(node, in_header);
  }

 private:
  int access_reply_;
  std::atomic_uint64_t calls_to_lookup_ = 0;
  std::atomic_uint64_t calls_to_access_ = 0;
  std::atomic_uint64_t calls_to_non_root_getattr_ = 0;
  std::atomic_uint64_t calls_to_xattr_ = 0;
};

struct PermissionCheckTestCase {
  std::optional<int> need_cap;
  uint32_t want_init_flags;
  uint32_t file_type;
  std::function<void(const std::string&)> fn;
  uint64_t expected_lookup_count;
  uint64_t expected_access_count;
  uint64_t expected_non_root_getattr_count;
};

class FuseServerPermissionCheck : public FuseServerTest,
                                  public ::testing::WithParamInterface<PermissionCheckTestCase> {};

TEST_P(FuseServerPermissionCheck, PermissionCheck) {
  const PermissionCheckTestCase& test_case = GetParam();

  // TODO(https://fxbug.dev/317285180) don't skip on baseline
  if (test_case.need_cap && !test_helper::HasCapability(test_case.need_cap.value())) {
    GTEST_SKIP() << "Need extra capability " << test_case.need_cap.value();
  }

  std::shared_ptr<CountingFuseServer> server(new CountingFuseServer(test_case.want_init_flags, 0));
  switch (test_case.file_type) {
    case S_IFREG:
      ASSERT_TRUE(server->fs().AddFileAtRoot("node"));
      break;
    case S_IFDIR:
      ASSERT_TRUE(server->fs().AddDirAtRoot("node"));
      break;
    default:
      FAIL() << "Unexpected file type = " << test_case.file_type;
  }
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();
  EXPECT_EQ(server->LookupCount(), 0u);
  EXPECT_EQ(server->AccessCount(), 0u);
  EXPECT_EQ(server->NonRootGetAttrCount(), 0u);

  std::string path = GetMountDir() + "/node";
  ASSERT_NO_FATAL_FAILURE(test_case.fn(path));
  EXPECT_EQ(server->LookupCount(), test_case.expected_lookup_count);
  EXPECT_EQ(server->AccessCount(), test_case.expected_access_count);
  EXPECT_EQ(server->NonRootGetAttrCount(), test_case.expected_non_root_getattr_count);
}

void TestChdir(const std::string& path) {
  test_helper::ForkHelper fork_helper;
  // Run in a forked process to not modify the state of the current
  // process which may run other tests.
  fork_helper.RunInForkedProcess([&] { ASSERT_EQ(chdir(path.c_str()), 0) << strerror(errno); });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

void TestChroot(const std::string& path) {
  test_helper::ForkHelper fork_helper;
  // Run in a forked process to not modify the state of the current
  // process which may run other tests.
  fork_helper.RunInForkedProcess([&] { ASSERT_EQ(chroot(path.c_str()), 0) << strerror(errno); });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

void TestAccess(const std::string& path) {
  ASSERT_EQ(access(path.c_str(), R_OK), 0) << strerror(errno);
}

void TestExec(const std::string& path) {
  int ret = execl(path.c_str(), path.c_str(), nullptr);
  ASSERT_EQ(ret, -1);
  // Access check passes but we don't exec because there is no memory for this file.
  EXPECT_EQ(errno, ENOEXEC);
}

void TestStat(const std::string& path) {
  struct stat s;
  ASSERT_EQ(stat(path.c_str(), &s), 0) << strerror(errno);
}

void TestOpenWithFlags(const std::string& path, int flags) {
  fbl::unique_fd fd(open(path.c_str(), flags));
  ASSERT_TRUE(fd.is_valid());
}

INSTANTIATE_TEST_SUITE_P(FuseServerPermissionCheck, FuseServerPermissionCheck,
                         testing::Values(
                             // When performing a path walk, we should only use |FUSE_LOOKUP|
                             // for _initial_ permission/access checking.
                             PermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .file_type = S_IFREG,
                                 .fn = [](const std::string& path) {
                                   ASSERT_NO_FATAL_FAILURE(TestOpenWithFlags(path, O_RDWR));
                                 },
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 0,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .file_type = S_IFDIR,
                                 .fn = [](const std::string& path) {
                                   ASSERT_NO_FATAL_FAILURE(TestOpenWithFlags(path, O_RDONLY));
                                 },
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 0,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .file_type = S_IFREG,
                                 .fn = TestStat,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .file_type = S_IFDIR,
                                 .fn = TestStat,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             },
                             // These are the same as the above, but with the `FUSE_POSIX_ACL`
                             // init flag set.
                             PermissionCheckTestCase{
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .file_type = S_IFREG,
                                 .fn = [](const std::string& path) {
                                   ASSERT_NO_FATAL_FAILURE(TestOpenWithFlags(path, O_RDWR));
                                 },
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .file_type = S_IFDIR,
                                 .fn = [](const std::string& path) {
                                   ASSERT_NO_FATAL_FAILURE(TestOpenWithFlags(path, O_RDONLY));
                                 },
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .file_type = S_IFREG,
                                 .fn = TestStat,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .file_type = S_IFDIR,
                                 .fn = TestStat,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             },

                             // Only the |access|, |chdir| and |chroot| family of
                             // syscalls may trigger |FUSE_ACCESS|.
                             PermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .file_type = S_IFREG,
                                 .fn = TestAccess,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 1,
                                 .expected_non_root_getattr_count = 0,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .file_type = S_IFREG,
                                 .fn = TestExec,
                                 .expected_lookup_count = test_helper::IsStarnix() ? 1u : 2u,
                                 // Importantly, we don't do any access checks during exec.
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = test_helper::IsStarnix() ? 1u
                                                                                             : 2u,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .file_type = S_IFDIR,
                                 .fn = TestAccess,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 1,
                                 .expected_non_root_getattr_count = 0,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .file_type = S_IFDIR,
                                 .fn = TestChdir,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 1,
                                 .expected_non_root_getattr_count = 0,
                             },
                             PermissionCheckTestCase{
                                 .need_cap = CAP_SYS_CHROOT,
                                 .want_init_flags = 0,
                                 .file_type = S_IFDIR,
                                 .fn = TestChroot,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 1,
                                 .expected_non_root_getattr_count = 0,
                             },
                             // These are the same as the above, but with the `FUSE_POSIX_ACL`
                             // init flag set.
                             PermissionCheckTestCase{
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .file_type = S_IFREG,
                                 .fn = TestAccess,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .file_type = S_IFDIR,
                                 .fn = TestAccess,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             },
                             PermissionCheckTestCase{
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .file_type = S_IFDIR,
                                 .fn = TestChdir,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             },
                             PermissionCheckTestCase{
                                 .need_cap = CAP_SYS_CHROOT,
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .file_type = S_IFDIR,
                                 .fn = TestChroot,
                                 .expected_lookup_count = 1,
                                 .expected_access_count = 0,
                                 .expected_non_root_getattr_count = 1,
                             }));

class FuseServerBypassAccessTest : public FuseServerTest,
                                   public ::testing::WithParamInterface<BypassAccessTestCase> {};

TEST_P(FuseServerBypassAccessTest, BypassAccess) {
  constexpr char kSomeFile1Name[] = "somefile1";
  constexpr char kSomeFile2Name[] = "somefile2";
  const BypassAccessTestCase& test_case = GetParam();

  std::shared_ptr<CountingFuseServer> server(
      new CountingFuseServer(test_case.want_init_flags, test_case.access_reply));
  FileSystem& fs = server->fs();
  ASSERT_TRUE(fs.AddFileAtRoot(kSomeFile1Name));
  ASSERT_TRUE(fs.AddFileAtRoot(kSomeFile2Name));
  ASSERT_TRUE(Mount(server, /*mount_flags=*/0, test_case.extra_mount_options));

  server->WaitForInit();
  EXPECT_EQ(server->AccessCount(), 0u);

  InThreadWithoutCapDacOverride([&]() {
    auto check_access = [&, max_access_count = test_case.max_access_count](const char* file) {
      const std::string filename = GetMountDir() + "/" + file;
      ASSERT_EQ(access(filename.c_str(), R_OK), 0) << strerror(errno);
      EXPECT_EQ(server->AccessCount(), max_access_count);
    };

    // No matter how many times we access a file, we should have only ever made
    // the |FUSE_ACCESS| request |params.max_access_count| times for the lifetime
    // of the connection/server.
    for (int i = 0; i < 3; ++i) {
      ASSERT_NO_FATAL_FAILURE(check_access(kSomeFile1Name));
    }

    // Accessing another file shouldn't change the access count since it is still
    // part of the same connection.
    ASSERT_NO_FATAL_FAILURE(check_access(kSomeFile2Name));
  });
}

INSTANTIATE_TEST_SUITE_P(
    FuseServerBypassAccessTest, FuseServerBypassAccessTest,
    testing::Values(
        // The kernel should stop sending |FUSE_ACCESS| requests once we send an
        // |ENOSYS| response.
        BypassAccessTestCase{.want_init_flags = 0, .access_reply = -ENOSYS, .max_access_count = 1},
        // The kernel should never send a |FUSE_ACCESS| request if we set the
        // |FUSE_POSIX_ACL| init flag.
        BypassAccessTestCase{
            .want_init_flags = FUSE_POSIX_ACL, .access_reply = 0, .max_access_count = 0},
        // The kernel never sends a |FUSE_ACCESS| request when mounted with
        // |default_permissions|.
        BypassAccessTestCase{.want_init_flags = 0,
                             .access_reply = 0,
                             .max_access_count = 0,
                             .extra_mount_options = "default_permissions"}));

TEST_F(FuseServerTest, BypassUnsupportedXAttr) {
  constexpr char kAttrName[] = "user.test";
  constexpr char kAttrValue[] = "value";

  auto server = std::make_shared<CountingFuseServer>(/* want_init_flags= */ 0,
                                                     /* access_reply= */ 0);
  ASSERT_TRUE(server->fs().AddFileAtRoot("somefile1"));
  ASSERT_TRUE(server->fs().AddFileAtRoot("somefile2"));
  ASSERT_TRUE(Mount(server));

  server->WaitForInit();
  EXPECT_EQ(server->XAttrCount(), 0u);

  const std::string file1 = GetMountDir() + "/somefile1";
  const std::string file2 = GetMountDir() + "/somefile2";

  for (const std::string& file : {file1, file1, file2}) {
    EXPECT_THAT(getxattr(file.c_str(), kAttrName, nullptr, 0), SyscallFailsWithErrno(EOPNOTSUPP));
    EXPECT_THAT(setxattr(file.c_str(), kAttrName, kAttrValue, sizeof(kAttrValue), 0),
                SyscallFailsWithErrno(EOPNOTSUPP));
    EXPECT_THAT(removexattr(file.c_str(), kAttrName), SyscallFailsWithErrno(EOPNOTSUPP));
    EXPECT_THAT(listxattr(file.c_str(), nullptr, 0), SyscallFailsWithErrno(EOPNOTSUPP));
    EXPECT_EQ(server->XAttrCount(), 4u);
  }
}

class FuseServerXAttrHooksTest : public FuseServerTest,
                                 public ::testing::WithParamInterface<uint32_t> {};

TEST_P(FuseServerXAttrHooksTest, RoundTrip) {
  static constexpr char kAttrName[] = "user.hook_test";

  class XAttrRoundTripServer : public FuseServer {
   public:
    explicit XAttrRoundTripServer(uint32_t want_init_flags) : FuseServer(want_init_flags) {}

    uint32_t LastSetFlags() const { return last_set_flags_.load(std::memory_order_acquire); }
    uint32_t LastSetSize() const { return last_set_size_.load(std::memory_order_acquire); }
    uint32_t LastGetSize() const { return last_get_size_.load(std::memory_order_acquire); }

   protected:
    testing::AssertionResult HandleInit(const struct fuse_in_header& in_header,
                                        const struct fuse_init_in* init_in) override {
      OK_OR_RETURN(SendInitResponse(in_header, want_init_flags() & init_in->flags));
      NotifyInitWaiters();
      return testing::AssertionSuccess();
    }

    testing::AssertionResult HandleSetXAttr(const std::shared_ptr<Node>& node,
                                            const struct fuse_in_header& in_header,
                                            const struct fuse_setxattr_in* setxattr_in,
                                            const char* name, const void* value) override {
      if (std::string_view(name) != kAttrName) {
        return WriteDataFreeResponse(in_header, -ENODATA);
      }
      last_set_flags_.store(setxattr_in->flags, std::memory_order_release);
      last_set_size_.store(setxattr_in->size, std::memory_order_release);
      std::scoped_lock guard(mtx_);
      bool exists = xattrs_.contains(name);
      if ((setxattr_in->flags & XATTR_CREATE) != 0 && exists) {
        return WriteDataFreeResponse(in_header, -EEXIST);
      }
      if ((setxattr_in->flags & XATTR_REPLACE) != 0 && !exists) {
        return WriteDataFreeResponse(in_header, -ENODATA);
      }
      const auto* bytes = reinterpret_cast<const char*>(value);
      xattrs_[name] = std::string(bytes, setxattr_in->size);
      return WriteAckResponse(in_header);
    }

    testing::AssertionResult HandleGetXAttr(const std::shared_ptr<Node>& node,
                                            const struct fuse_in_header& in_header,
                                            const struct fuse_getxattr_in* getxattr_in,
                                            const char* name) override {
      if (std::string_view(name) != kAttrName) {
        return WriteDataFreeResponse(in_header, -ENODATA);
      }
      last_get_size_.store(getxattr_in->size, std::memory_order_release);
      std::scoped_lock guard(mtx_);
      auto it = xattrs_.find(name);
      if (it == xattrs_.end()) {
        return WriteDataFreeResponse(in_header, -ENODATA);
      }
      const std::string& val = it->second;
      if (getxattr_in->size == 0) {
        fuse_getxattr_out out = {.size = static_cast<uint32_t>(val.size())};
        return WriteStructResponse(in_header, out);
      }
      if (getxattr_in->size < val.size()) {
        return WriteDataFreeResponse(in_header, -ERANGE);
      }
      return WriteDataResponse(in_header, val.data(), val.size());
    }

    testing::AssertionResult HandleRemoveXAttr(const std::shared_ptr<Node>& node,
                                               const struct fuse_in_header& in_header,
                                               const char* name) override {
      if (std::string_view(name) != kAttrName) {
        return WriteDataFreeResponse(in_header, -ENODATA);
      }
      std::scoped_lock guard(mtx_);
      if (xattrs_.erase(name) == 0) {
        return WriteDataFreeResponse(in_header, -ENODATA);
      }
      return WriteAckResponse(in_header);
    }

   private:
    std::mutex mtx_;
    std::unordered_map<std::string, std::string> xattrs_ __TA_GUARDED(mtx_);
    std::atomic<uint32_t> last_set_flags_ = 0;
    std::atomic<uint32_t> last_set_size_ = 0;
    std::atomic<uint32_t> last_get_size_ = 0;
  };

  const uint32_t want_init_flags = GetParam();
  auto server = std::make_shared<XAttrRoundTripServer>(want_init_flags);
  ASSERT_TRUE(server->fs().AddFileAtRoot("xattr_file"));
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  EXPECT_EQ(server->negotiated_init_flags(), server->kernel_init_flags() & want_init_flags);
  if ((server->negotiated_init_flags() & want_init_flags) != want_init_flags) {
    ASSERT_FALSE(test_helper::IsStarnix());
    GTEST_SKIP() << "Kernel does not advertise requested FUSE init flags: "
                 << fxl::StringPrintf("0x%x", want_init_flags);
  }

  const std::string file_path = GetMountDir() + "/xattr_file";
  constexpr std::string_view kInitialValue = "hello";
  constexpr std::string_view kUpdatedValue = "world!";

  ASSERT_THAT(setxattr(file_path.c_str(), kAttrName, kInitialValue.data(), kInitialValue.size(),
                       XATTR_CREATE),
              SyscallSucceeds());
  EXPECT_EQ(server->LastSetFlags(), static_cast<uint32_t>(XATTR_CREATE));
  EXPECT_EQ(server->LastSetSize(), kInitialValue.size());
  EXPECT_THAT(setxattr(file_path.c_str(), kAttrName, kInitialValue.data(), kInitialValue.size(),
                       XATTR_CREATE),
              SyscallFailsWithErrno(EEXIST));

  EXPECT_THAT(getxattr(file_path.c_str(), kAttrName, nullptr, 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kInitialValue.size())));
  EXPECT_EQ(server->LastGetSize(), 0u);

  char small_buf[2] = {};
  EXPECT_THAT(getxattr(file_path.c_str(), kAttrName, small_buf, sizeof(small_buf)),
              SyscallFailsWithErrno(ERANGE));
  EXPECT_EQ(server->LastGetSize(), sizeof(small_buf));

  char buf[16] = {};
  ASSERT_THAT(getxattr(file_path.c_str(), kAttrName, buf, sizeof(buf)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kInitialValue.size())));
  EXPECT_EQ(server->LastGetSize(), sizeof(buf));
  EXPECT_EQ(std::string_view(buf, kInitialValue.size()), kInitialValue);

  ASSERT_THAT(setxattr(file_path.c_str(), kAttrName, kUpdatedValue.data(), kUpdatedValue.size(),
                       XATTR_REPLACE),
              SyscallSucceeds());
  EXPECT_EQ(server->LastSetFlags(), static_cast<uint32_t>(XATTR_REPLACE));
  EXPECT_EQ(server->LastSetSize(), kUpdatedValue.size());

  ASSERT_THAT(getxattr(file_path.c_str(), kAttrName, buf, sizeof(buf)),
              SyscallSucceedsWithValue(static_cast<ssize_t>(kUpdatedValue.size())));
  EXPECT_EQ(std::string_view(buf, kUpdatedValue.size()), kUpdatedValue);

  ASSERT_THAT(removexattr(file_path.c_str(), kAttrName), SyscallSucceeds());
  EXPECT_THAT(getxattr(file_path.c_str(), kAttrName, nullptr, 0), SyscallFailsWithErrno(ENODATA));
  EXPECT_THAT(setxattr(file_path.c_str(), kAttrName, kUpdatedValue.data(), kUpdatedValue.size(),
                       XATTR_REPLACE),
              SyscallFailsWithErrno(ENODATA));
}

INSTANTIATE_TEST_SUITE_P(FuseServerXAttrHooksTest, FuseServerXAttrHooksTest,
                         testing::Values(0u, kFuseSetXAttrExt));

TEST_F(FuseServerTest, InterruptDeferredRequest) {
  static constexpr char kAttrName[] = "user.interrupt_test";
  static constexpr std::string_view kAttrValue = "ok";

  class InterruptServer : public FuseServer {
   public:
    fuse_in_header WaitForDeferredGetXAttr() {
      std::unique_lock guard(mtx_);
      cv_.wait(guard, [&] { return has_deferred_hdr_; });
      return deferred_hdr_;
    }

    uint64_t WaitForInterrupt() {
      std::unique_lock guard(mtx_);
      cv_.wait(guard, [&] { return has_interrupt_; });
      return interrupted_unique_;
    }

    testing::AssertionResult CompleteGetXAttr(const fuse_in_header& in_header,
                                              std::string_view value) {
      return WriteDataResponse(in_header, value.data(), value.size());
    }

   protected:
    testing::AssertionResult HandleGetXAttr(const std::shared_ptr<Node>& node,
                                            const struct fuse_in_header& in_header,
                                            const struct fuse_getxattr_in* getxattr_in,
                                            const char* name) override {
      if (std::string_view(name) != kAttrName) {
        return WriteDataFreeResponse(in_header, -ENODATA);
      }
      std::scoped_lock guard(mtx_);
      deferred_hdr_ = in_header;
      has_deferred_hdr_ = true;
      cv_.notify_all();
      return testing::AssertionSuccess();
    }

    testing::AssertionResult HandleInterrupt(
        const struct fuse_in_header& in_header,
        const struct fuse_interrupt_in* interrupt_in) override {
      {
        std::scoped_lock guard(mtx_);
        interrupted_unique_ = interrupt_in->unique;
        has_interrupt_ = true;
        cv_.notify_all();
      }
      return FuseServer::HandleInterrupt(in_header, interrupt_in);
    }

   private:
    std::mutex mtx_;
    std::condition_variable cv_;
    fuse_in_header deferred_hdr_ = {};
    bool has_deferred_hdr_ = false;
    uint64_t interrupted_unique_ = 0;
    bool has_interrupt_ = false;
  };

  test_helper::ScopedSigAction scoped_sigusr1(SIGUSR1, +[](int) {});

  auto server = std::make_shared<InterruptServer>();
  ASSERT_TRUE(server->fs().AddFileAtRoot("interrupt_file"));
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  const std::string file_path = GetMountDir() + "/interrupt_file";
  fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  char buf[16] = {};
  ssize_t read_len = -1;
  int client_errno = 0;
  std::thread client_thread([&] {
    read_len = fgetxattr(fd.get(), kAttrName, buf, sizeof(buf));
    client_errno = errno;
  });
  std::optional<fuse_in_header> pending_reply;
  auto cleanup = fit::defer([&] {
    if (pending_reply.has_value()) {
      EXPECT_TRUE(server->CompleteGetXAttr(*pending_reply, kAttrValue));
    }
    if (client_thread.joinable()) {
      client_thread.join();
    }
  });

  pending_reply = server->WaitForDeferredGetXAttr();
  ASSERT_EQ(pthread_kill(client_thread.native_handle(), SIGUSR1), 0);
  EXPECT_EQ(server->WaitForInterrupt(), pending_reply->unique);

  const fuse_in_header reply = *pending_reply;
  pending_reply.reset();
  ASSERT_TRUE(server->CompleteGetXAttr(reply, kAttrValue));
  client_thread.join();

  ASSERT_EQ(read_len, static_cast<ssize_t>(kAttrValue.size())) << strerror(client_errno);
  EXPECT_EQ(std::string_view(buf, static_cast<size_t>(read_len)), kAttrValue);
}

enum class ExpectedGetAttrBehaviour {
  kNone,
  kOncePerFile,
  kOncePerAccess,
};

uint64_t ExpectedGetAttrsValue(ExpectedGetAttrBehaviour behaviour, uint64_t access_count) {
  switch (behaviour) {
    case ExpectedGetAttrBehaviour::kNone:
      return 0;
    case ExpectedGetAttrBehaviour::kOncePerFile:
      return std::min(access_count, static_cast<uint64_t>(1));
    case ExpectedGetAttrBehaviour::kOncePerAccess:
      return access_count;
  }
}

struct CacheAttributesTestCase {
  uint64_t lookup_attr_timeout;
  uint64_t getattr_attr_timeout;
  ExpectedGetAttrBehaviour expected_getattr_behaviour;
};

class FuseServerCacheAttributesTest
    : public FuseServerTest,
      public ::testing::WithParamInterface<CacheAttributesTestCase> {};

TEST_P(FuseServerCacheAttributesTest, CacheAttributes) {
  constexpr char kSomeFile1Name[] = "somefile1";
  constexpr char kSomeFile2Name[] = "somefile2";
  const CacheAttributesTestCase& test_case = GetParam();

  class CacheAttributesServer : public FuseServer {
   public:
    CacheAttributesServer(uint64_t lookup_attr_valid, uint64_t getattr_attr_valid)
        : FuseServer(FUSE_POSIX_ACL),
          lookup_attr_valid_(lookup_attr_valid),
          getattr_attr_valid_(getattr_attr_valid) {}

    uint64_t NonRootGetAttrCount() {
      return calls_to_non_root_getattr_.load(std::memory_order_relaxed);
    }

   protected:
    testing::AssertionResult HandleLookup(const std::shared_ptr<Node>& node,
                                          const struct fuse_in_header& in_header,
                                          const char* name) override {
      fuse_entry_out entry_out;
      if (!HandleLookupInner(node, in_header, name, entry_out)) {
        return testing::AssertionSuccess();
      }
      // Instruct the kernel to not immediately evict the |dcache| entry (|dentry|)
      // for this node by setting a really high entry value. This value is used to
      // determine when a FUSE-based |dentry| has gone stale. This test isn't focused
      // on the |dcache| or |dentry| so this is ok. For more details, see:
      //  - https://www.halolinux.us/kernel-reference/the-dentry-cache.html
      //  - https://www.kernel.org/doc/html/latest/filesystems/path-lookup.html
      //  - https://lwn.net/Articles/649115/
      //  -
      //  https://www.infradead.org/~mchehab/kernel_docs/filesystems/path-walking.html#dcache-name-lookup
      entry_out.entry_valid = std::numeric_limits<uint64_t>::max();
      entry_out.attr_valid = lookup_attr_valid_;
      return WriteStructResponse(in_header, entry_out);
    }

    testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_getattr_in* getattr_in) override {
      if (in_header.nodeid != FUSE_ROOT_ID) {
        calls_to_non_root_getattr_.fetch_add(1, std::memory_order_relaxed);
      }
      fuse_attr_out attr_out = {};
      node->PopulateAttr(attr_out);
      attr_out.attr_valid = getattr_attr_valid_;
      return WriteStructResponse(in_header, attr_out);
    }

   private:
    uint64_t lookup_attr_valid_;
    uint64_t getattr_attr_valid_;
    std::atomic_uint64_t calls_to_non_root_getattr_ = 0;
  };

  std::shared_ptr<CacheAttributesServer> server(
      new CacheAttributesServer(test_case.lookup_attr_timeout, test_case.getattr_attr_timeout));
  FileSystem& fs = server->fs();
  ASSERT_TRUE(fs.AddFileAtRoot(kSomeFile1Name));
  ASSERT_TRUE(fs.AddFileAtRoot(kSomeFile2Name));
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();
  EXPECT_EQ(server->NonRootGetAttrCount(), 0u);

  InThreadWithoutCapDacOverride([&]() {
    auto check_getattr = [&](const char* file, uint64_t expected_getattrs) {
      const std::string filename = GetMountDir() + "/" + file;
      ASSERT_EQ(access(filename.c_str(), R_OK), 0) << strerror(errno);
      EXPECT_EQ(server->NonRootGetAttrCount(), expected_getattrs);
    };

    uint64_t count_after_file1;
    for (uint64_t i = 1; i <= 3; ++i) {
      count_after_file1 = ExpectedGetAttrsValue(test_case.expected_getattr_behaviour, i);
      ASSERT_NO_FATAL_FAILURE(check_getattr(kSomeFile1Name, count_after_file1));
    }

    for (uint64_t i = 1; i <= 5; ++i) {
      ASSERT_NO_FATAL_FAILURE(check_getattr(
          kSomeFile2Name,
          count_after_file1 + ExpectedGetAttrsValue(test_case.expected_getattr_behaviour, i)));
    }
  });
}

INSTANTIATE_TEST_SUITE_P(
    FuseServerCacheAttributesTest, FuseServerCacheAttributesTest,
    testing::Values(
        // When we don't cache the attributes, expect the kernel to refresh the
        // attributes each call.
        CacheAttributesTestCase{
            .lookup_attr_timeout = 0,
            .getattr_attr_timeout = 0,
            .expected_getattr_behaviour = ExpectedGetAttrBehaviour::kOncePerAccess},

        // When we respond to the lookup request with a cache timeout, it should
        // be respected.
        CacheAttributesTestCase{.lookup_attr_timeout = std::numeric_limits<uint64_t>::max(),
                                .getattr_attr_timeout = 0,
                                .expected_getattr_behaviour = ExpectedGetAttrBehaviour::kNone},
        // When don't provide a cache timeout with lookup, but do for getattr,
        // respect the cached attributes after the getattr request.
        CacheAttributesTestCase{
            .lookup_attr_timeout = 0,
            .getattr_attr_timeout = std::numeric_limits<uint64_t>::max(),
            .expected_getattr_behaviour = ExpectedGetAttrBehaviour::kOncePerFile}));

struct PathWalkRefreshDirEntryTestCase {
  bool modify_nodeid;
  bool modify_generation;
  uint64_t entry_valid_forever;
  uint64_t expected_extra_lookups;
};

class FusePathWalkRefreshDirEntryTest
    : public FuseServerTest,
      public testing::WithParamInterface<PathWalkRefreshDirEntryTestCase> {};

TEST_P(FusePathWalkRefreshDirEntryTest, PathWalkRefreshDirEntry) {
  const PathWalkRefreshDirEntryTestCase& test_case = GetParam();

  std::shared_ptr<CountingFuseServer> server(new CountingFuseServer(0, 0));
  FileSystem& fs = server->fs();
  std::shared_ptr<Directory> dir1 = fs.AddDirAtRoot("dir1");
  std::shared_ptr<Directory> dir2 = fs.AddDirAt(dir1, "dir2");
  std::shared_ptr<File> file = fs.AddFileAt(dir2, "file");
  if (test_case.entry_valid_forever) {
    dir1->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
    dir2->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
    file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  }
  ASSERT_TRUE(Mount(server));
  EXPECT_EQ(server->LookupCount(), 0u);

  constexpr uint64_t kNumberOfNodesInPath = 3;
  const uint64_t extra_subsequent_lookups_per_node =
      test_case.entry_valid_forever ? 0 : kNumberOfNodesInPath;
  const uint64_t expected_initial_lookup_count = kNumberOfNodesInPath;
  std::string filename = GetMountDir() + "/dir1/dir2/file";

  auto check_open = [&]() {
    fbl::unique_fd fd(open(filename.c_str(), O_RDWR));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  };

  ASSERT_NO_FATAL_FAILURE(check_open());
  EXPECT_EQ(server->LookupCount(), expected_initial_lookup_count);

  ASSERT_NO_FATAL_FAILURE(check_open());
  EXPECT_EQ(server->LookupCount(),
            expected_initial_lookup_count + extra_subsequent_lookups_per_node);

  // When the kernel attempts to refresh the entry and sees a node ID or generation
  // different from what the kernel has cached for the same name, the kernel will
  // discard the cached entry and perform a fresh lookup to create a new entry
  // for the node with a different ID/generation pair but with the same name. Note
  // that different ID/generation pairs are interpreted as a completely different
  // nodes, but no two nodes may have the same ID, even if nodes have the same name
  // in the same directory.
  if (test_case.modify_nodeid) {
    fs.UpdateNodeId(dir2);
  }
  if (test_case.modify_generation) {
    dir2->IncrementGeneration();
  }
  ASSERT_NO_FATAL_FAILURE(check_open());
  EXPECT_EQ(server->LookupCount(), expected_initial_lookup_count +
                                       (2 * extra_subsequent_lookups_per_node) +
                                       test_case.expected_extra_lookups);
}

INSTANTIATE_TEST_SUITE_P(FusePathWalkRefreshDirEntryTest, FusePathWalkRefreshDirEntryTest,
                         testing::Values(
                             PathWalkRefreshDirEntryTestCase{
                                 .modify_nodeid = false,
                                 .modify_generation = false,
                                 .entry_valid_forever = false,
                                 .expected_extra_lookups = 0,
                             },
                             PathWalkRefreshDirEntryTestCase{
                                 .modify_nodeid = false,
                                 .modify_generation = true,
                                 .entry_valid_forever = false,
                                 .expected_extra_lookups = 1,
                             },
                             PathWalkRefreshDirEntryTestCase{
                                 .modify_nodeid = true,
                                 .modify_generation = false,
                                 .entry_valid_forever = false,
                                 .expected_extra_lookups = 1,
                             },
                             PathWalkRefreshDirEntryTestCase{
                                 .modify_nodeid = true,
                                 .modify_generation = true,
                                 .entry_valid_forever = false,
                                 .expected_extra_lookups = 1,
                             },

                             // Same as above but with entryies valid forever.
                             PathWalkRefreshDirEntryTestCase{
                                 .modify_nodeid = false,
                                 .modify_generation = false,
                                 .entry_valid_forever = true,
                                 .expected_extra_lookups = 0,
                             },
                             PathWalkRefreshDirEntryTestCase{
                                 .modify_nodeid = false,
                                 .modify_generation = true,
                                 .entry_valid_forever = true,
                                 .expected_extra_lookups = 0,
                             },
                             PathWalkRefreshDirEntryTestCase{
                                 .modify_nodeid = true,
                                 .modify_generation = false,
                                 .entry_valid_forever = true,
                                 .expected_extra_lookups = 0,
                             },
                             PathWalkRefreshDirEntryTestCase{
                                 .modify_nodeid = true,
                                 .modify_generation = true,
                                 .entry_valid_forever = true,
                                 .expected_extra_lookups = 0,
                             }));

struct DirPermissionCheckTestCase {
  uint32_t want_init_flags;
  uint32_t perms;
  bool expect_open;
};

class FuseDirPermissionCheck : public FuseServerTest,
                               public ::testing::WithParamInterface<DirPermissionCheckTestCase> {};

TEST_P(FuseDirPermissionCheck, DirPermissionCheck) {
  const DirPermissionCheckTestCase& test_case = GetParam();

  std::shared_ptr<FuseServer> server(new FuseServer(test_case.want_init_flags));
  FileSystem& fs = server->fs();
  std::shared_ptr<Directory> dir = fs.AddDirAtRoot("dir");
  ASSERT_TRUE(fs.AddFileAt(dir, "node"));
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  std::string path = GetMountDir() + "/dir/node";
  dir->SetPermissions(test_case.perms);
  InThreadWithoutCapDacOverride([&]() {
    fbl::unique_fd fd(open(path.c_str(), O_RDONLY));
    EXPECT_EQ(fd.is_valid(), test_case.expect_open);
  });
}

INSTANTIATE_TEST_SUITE_P(FuseDirPermissionCheck, FuseDirPermissionCheck,
                         testing::Values(
                             DirPermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .perms = S_IRWXU | S_IRWXG | S_IRWXO,
                                 .expect_open = true,
                             },
                             DirPermissionCheckTestCase{
                                 .want_init_flags = 0,
                                 .perms = 0,
                                 .expect_open = true,
                             },
                             DirPermissionCheckTestCase{
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .perms = S_IRWXU | S_IRWXG | S_IRWXO,
                                 .expect_open = true,
                             },
                             DirPermissionCheckTestCase{
                                 .want_init_flags = FUSE_POSIX_ACL,
                                 .perms = 0,
                                 .expect_open = false,
                             }));

TEST_F(FuseServerTest, ExecAccessDenied) {
  std::shared_ptr<FuseServer> server(new FuseServer(0));
  FileSystem& fs = server->fs();
  std::shared_ptr<Directory> dir = fs.AddDirAtRoot("dir");
  auto file = fs.AddFileAt(dir, "node");
  ASSERT_TRUE(file);
  file->SetPermissions(S_IRUSR | S_IWUSR | S_IRGRP | S_IWGRP | S_IROTH | S_IWOTH);
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  std::string path = GetMountDir() + "/dir/node";
  InThreadWithoutCapDacOverride([&]() {
    int ret = execl(path.c_str(), path.c_str(), nullptr);
    EXPECT_EQ(ret, -1);
    EXPECT_EQ(errno, EACCES);
  });
}

// Verifies that resolving a `#!` script interpreter on a FUSE mount during
// `execve` performs a blocking FUSE lookup cleanly without lock-ordering issues.
TEST_F(FuseServerTest, ExecScriptWithMissingFuseInterpreterReturnsEnoent) {
  auto server = std::make_shared<CountingFuseServer>(0, 0);
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  test_helper::ScopedTempDir script_dir;
  ASSERT_FALSE(script_dir.path().empty());
  std::string script_path = script_dir.path() + "/script";
  std::string script_content = "#!" + GetMountDir() + "/missing_interpreter\n";
  {
    fbl::unique_fd fd(open(script_path.c_str(), O_CREAT | O_WRONLY | O_TRUNC, 0755));
    ASSERT_THAT(fd.get(), SyscallSucceeds());
    ASSERT_THAT(fchmod(fd.get(), 0755), SyscallSucceeds());
    ASSERT_THAT(HANDLE_EINTR(write(fd.get(), script_content.data(), script_content.size())),
                SyscallSucceedsWithValue(static_cast<ssize_t>(script_content.size())));
  }

  ASSERT_EQ(server->LookupCount(), 0u);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    char* const argv[] = {script_path.data(), nullptr};
    char* const envp[] = {nullptr};
    EXPECT_THAT(execve(script_path.c_str(), argv, envp), SyscallFailsWithErrno(ENOENT));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  EXPECT_GT(server->LookupCount(), 0u);
}

struct MkPermissionCheckTestCase {
  uint32_t want_init_flags;
  uint32_t perms;
  int expected_errno;
};

class FuseMkPermissionCheck
    : public FuseServerTest,
      public ::testing::WithParamInterface<
          std::tuple<std::function<int(const std::string&)>, MkPermissionCheckTestCase>> {};

TEST_P(FuseMkPermissionCheck, MkPermissionCheck) {
  const std::tuple<std::function<int(const std::string&)>, MkPermissionCheckTestCase>& param =
      GetParam();
  const std::function<int(const std::string&)>& test_fn = std::get<0>(param);
  const MkPermissionCheckTestCase& test_case = std::get<1>(param);

  std::shared_ptr<FuseServer> server(new FuseServer(test_case.want_init_flags));
  FileSystem& fs = server->fs();
  std::shared_ptr<Directory> dir = fs.AddDirAtRoot("dir");
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  std::string path = GetMountDir() + "/dir/node";
  dir->SetPermissions(test_case.perms);
  InThreadWithoutCapDacOverride([&]() {
    int ret = test_fn(path);
    if (test_case.expected_errno == 0) {
      EXPECT_EQ(ret, 0) << strerror(errno);
    } else {
      ASSERT_EQ(ret, -1);
      EXPECT_EQ(errno, test_case.expected_errno);
    }
  });
}

INSTANTIATE_TEST_SUITE_P(
    FuseMkPermissionCheck, FuseMkPermissionCheck,
    testing::Combine(
        testing::Values([](const std::string& path) { return mknod(path.c_str(), 0, 0); },
                        [](const std::string& path) { return mkdir(path.c_str(), 0); }),
        testing::Values(
            MkPermissionCheckTestCase{
                .want_init_flags = 0,
                .perms = S_IRWXU | S_IRWXG | S_IRWXO,
                .expected_errno = 0,
            },
            MkPermissionCheckTestCase{
                .want_init_flags = 0,
                .perms = 0,
                .expected_errno = 0,
            },
            MkPermissionCheckTestCase{
                .want_init_flags = FUSE_POSIX_ACL,
                .perms = S_IRWXU | S_IRWXG | S_IRWXO,
                .expected_errno = 0,
            },
            MkPermissionCheckTestCase{
                .want_init_flags = FUSE_POSIX_ACL,
                .perms = 0,
                .expected_errno = EACCES,
            })));

TEST_F(FuseServerTest, InvalidateMountDir) {
  std::shared_ptr<FuseServer> parent_server(new FuseServer());
  std::shared_ptr<Directory> mount_dir = parent_server->fs().AddDirAtRoot("mount_dir");
  ASSERT_TRUE(mount_dir);
  ASSERT_TRUE(Mount(parent_server));

  std::shared_ptr<FuseServer> child_server(new FuseServer());
  ASSERT_TRUE(child_server->fs().AddFileAtRoot("node"));

  const std::string child_mount_dir = GetMountDir() + "/mount_dir";
  ASSERT_TRUE(child_server->Mount(child_mount_dir));
  std::thread child_mount_thread([&] {
    while (child_server->ServeOnce()) {
    }
  });
  auto cleanup_child_mount = fit::defer([&]() {
    child_server->Stop();
    child_mount_thread.join();
    umount2(child_mount_dir.c_str(), MNT_DETACH);
  });
  const std::string node_path = child_mount_dir + "/node";
  ASSERT_NO_FATAL_FAILURE(TestOpenWithFlags(node_path, O_RDONLY));
  // Synchronize with child_server so that the asynchronous FUSE_RELEASE from
  // closing the file in TestOpenWithFlags is drained before triggering the
  // implicit unmount below.
  ASSERT_NO_FATAL_FAILURE(TestStat(node_path));

  // The following open operation will trigger a revalidation on the child
  // mount directory which will fail because we update the generation. This
  // revalidation failure should trigger the implicit unmounting of the child
  // FUSE server.
  mount_dir->IncrementGeneration();
  ASSERT_EQ(open(node_path.c_str(), O_RDONLY), -1);
  EXPECT_EQ(errno, ENOENT);

  ASSERT_EQ(umount2(child_mount_dir.c_str(), MNT_DETACH), -1);
  EXPECT_EQ(errno, EINVAL);
}

TEST_F(FuseServerTest, ReadDir) {
  std::shared_ptr<FuseServer> parent_server(new FuseServer());
  std::shared_ptr<Directory> mount_dir = parent_server->fs().AddDirAtRoot("dir");
  ASSERT_TRUE(mount_dir);
  ASSERT_TRUE(Mount(parent_server));
  const std::string dir_path = GetMountDir() + "/dir";

  fbl::unique_fd fd(open(dir_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid());
  char buf[4096];
  ASSERT_EQ(read(fd.get(), buf, 4096), -1);
  ASSERT_EQ(errno, EISDIR);
}

// Custom FUSE server mock that disables PASSTHROUGH and handles standard FUSE_READ.
class NonPassthroughReadServer : public FuseServer {
 public:
  NonPassthroughReadServer() : FuseServer() {}

  testing::AssertionResult HandleRead(std::shared_ptr<Node> node,
                                      const struct fuse_in_header& in_header,
                                      const struct fuse_read_in* read_in) override {
    // Respond with mock data filled with 'L' (matching our bounds check test)
    std::string response_data(read_in->size, 'L');
    return WriteDataResponse(in_header, response_data.data(), response_data.size());
  }
};

// Test Case: Verify standard non-passthrough FUSE read caps target sizes at the EOF boundary.
TEST_F(FuseServerTest, StandardReadEOFCapping) {
  auto server = std::make_shared<NonPassthroughReadServer>();
  ASSERT_TRUE(Mount(server));

  // 1. Create a virtual regular file inside the mock VFS using native FileSystem methods.
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("witness");
  ASSERT_TRUE(file);
  file->SetSize(8589934592ULL);  // Set file size to 8 GB (Matches CTS largeFile)
  file->SetPermissions(0600);

  std::string file_path = GetMountDir() + "/witness";
  fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid());

  // 2. positional read (pread64) 128 bytes at: 8GB - 64 bytes
  char buffer[128];
  ssize_t read_bytes = pread64(fd.get(), buffer, 128, 8589934528ULL);  // 8GB - 64

  // 3. Expected Capping: Starnix must detect EOF boundary, cap read request size to 64 bytes
  //    BEFORE sending to userspace, and return only 64 bytes!
  ASSERT_EQ(read_bytes, 64) << strerror(errno);

  for (int i = 0; i < 64; i++) {
    EXPECT_EQ(buffer[i], 'L');
  }
}

#ifndef FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2
#define FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2 _IOW(229, 126, uint32_t)
#endif

#ifndef FUSE_PASSTHROUGH
#define FUSE_PASSTHROUGH (1ULL << 63)
#endif

// In FUSE 7.36+, FUSE_PASSTHROUGH is bit 63, which maps to bit 31 in flags2.
// For earlier FUSE versions, FUSE_PASSTHROUGH was (1 << 31).
constexpr uint32_t kFusePassthroughFlag2 = (FUSE_PASSTHROUGH > 0xFFFFFFFFULL)
                                               ? static_cast<uint32_t>(FUSE_PASSTHROUGH >> 32)
                                               : static_cast<uint32_t>(FUSE_PASSTHROUGH);

class PassthroughMmapServer : public FuseServer {
 public:
  PassthroughMmapServer() : FuseServer() {}

  bool kernel_supports_passthrough() const { return kernel_supports_passthrough_; }

  void SetPassthrough(std::shared_ptr<Node> node, uint32_t passthrough_id) {
    std::lock_guard guard(mu_);
    passthrough_nodes_[node] = passthrough_id;
  }

  testing::AssertionResult HandleInit(const struct fuse_in_header& in_header,
                                      const struct fuse_init_in* init_in) override {
    uint32_t flags2 = 0;
    if (init_flags2() & kFusePassthroughFlag2) {
      kernel_supports_passthrough_ = true;
      flags2 |= kFusePassthroughFlag2;
    }
    OK_OR_RETURN(SendInitResponse(in_header, want_init_flags(), flags2));
    NotifyInitWaiters();
    return testing::AssertionSuccess();
  }

  testing::AssertionResult HandleOpen(const std::shared_ptr<Node>& node,
                                      const struct fuse_in_header& in_header,
                                      const struct fuse_open_in* open_in) override {
    struct fuse_open_out open_out = {};
    open_out.fh = GetNextFileHandle();
    {
      std::lock_guard guard(mu_);
      auto it = passthrough_nodes_.find(node);
      if (it != passthrough_nodes_.end()) {
        open_out.padding = it->second;
      }
    }
    return WriteStructResponse(in_header, open_out);
  }

 private:
  std::atomic<bool> kernel_supports_passthrough_ = false;
  std::mutex mu_;
  std::unordered_map<std::shared_ptr<Node>, uint32_t> passthrough_nodes_ __TA_GUARDED(mu_);
};

TEST_F(FuseServerTest, PassthroughMmap) {
  auto server = std::make_shared<PassthroughMmapServer>();
  std::shared_ptr<File> pt_file = server->fs().AddFileAtRoot("passthrough_file");
  ASSERT_TRUE(pt_file);
  pt_file->SetSize(4096);
  pt_file->SetPermissions(0666);

  std::shared_ptr<File> non_pt_file = server->fs().AddFileAtRoot("non_passthrough_file");
  ASSERT_TRUE(non_pt_file);
  non_pt_file->SetSize(4096);
  non_pt_file->SetPermissions(0666);

  ASSERT_TRUE(Mount(server));
  server->WaitForInit();
  if (!server->kernel_supports_passthrough()) {
    GTEST_SKIP() << "FUSE passthrough is not supported by the kernel";
  }

  // 1. Create a backing file to be used for FUSE passthrough.
  char backing_path[] = "/tmp/fuse_backing_XXXXXX";
  int backing_fd_raw = mkstemp(backing_path);
  ASSERT_GE(backing_fd_raw, 0) << strerror(errno);
  fbl::unique_fd backing_fd(backing_fd_raw);
  unlink(backing_path);

  ASSERT_EQ(ftruncate(backing_fd.get(), 4096), 0) << strerror(errno);
  const char test_data[] = "FUSE Passthrough Mmap Test Content";
  ASSERT_EQ(pwrite(backing_fd.get(), test_data, sizeof(test_data), 0),
            static_cast<ssize_t>(sizeof(test_data)))
      << strerror(errno);

  // 2. Register backing file with FUSE passthrough ioctl.
  int passthrough_id =
      ioctl(server->fuse_fd().get(), FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2, &backing_fd_raw);
  ASSERT_GT(passthrough_id, 0) << strerror(errno);
  server->SetPassthrough(pt_file, static_cast<uint32_t>(passthrough_id));

  // 3. Open the passthrough file via FUSE mount.
  std::string pt_path = GetMountDir() + "/passthrough_file";
  fbl::unique_fd pt_client_fd(open(pt_path.c_str(), O_RDWR));
  ASSERT_TRUE(pt_client_fd.is_valid()) << strerror(errno);

  // 4. Memory-map the passthrough file.
  void* addr = mmap(nullptr, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, pt_client_fd.get(), 0);
  ASSERT_NE(addr, MAP_FAILED) << strerror(errno);

  // 5. Verify the memory mapping content matches the backing file.
  EXPECT_STREQ(reinterpret_cast<const char*>(addr), test_data);

  // 6. Mutate data through the mapped memory.
  const char modified_data[] = "Modified via FUSE Passthrough Mmap!";
  memcpy(addr, modified_data, sizeof(modified_data));
  ASSERT_EQ(msync(addr, 4096, MS_SYNC), 0) << strerror(errno);
  ASSERT_EQ(munmap(addr, 4096), 0) << strerror(errno);

  // 7. Verify modifications are reflected on the backing file.
  char read_buf[64] = {};
  ASSERT_EQ(pread(backing_fd.get(), read_buf, sizeof(modified_data), 0),
            static_cast<ssize_t>(sizeof(modified_data)))
      << strerror(errno);
  EXPECT_STREQ(read_buf, modified_data);

  // 8. Verify non-passthrough file fails with ENODEV on mmap.
  std::string non_pt_path = GetMountDir() + "/non_passthrough_file";
  fbl::unique_fd non_pt_fd(open(non_pt_path.c_str(), O_RDWR));
  ASSERT_TRUE(non_pt_fd.is_valid()) << strerror(errno);

  void* non_pt_addr = mmap(nullptr, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, non_pt_fd.get(), 0);
  EXPECT_EQ(non_pt_addr, MAP_FAILED);
  EXPECT_EQ(errno, ENODEV);
}

#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 0x0002U
#endif

#ifndef MFD_EXEC
#define MFD_EXEC 0x0010U
#endif

#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#endif

#ifndef F_SEAL_WRITE
#define F_SEAL_WRITE 0x0008
#endif

#ifndef F_SEAL_FUTURE_WRITE
#define F_SEAL_FUTURE_WRITE 0x0010
#endif

#ifndef F_SEAL_EXEC
#define F_SEAL_EXEC 0x0020
#endif

// Passthrough FUSE server that dynamically registers a fresh passthrough handle on every
// `FUSE_OPEN`, so multiple `open()` / `execve()` calls on the same node each receive passthrough.
class DynamicPassthroughServer : public PassthroughMmapServer {
 public:
  void SetBackingFd(std::shared_ptr<Node> node, int fd) {
    std::scoped_lock guard(backing_mu_);
    if (fd < 0) {
      backing_fds_.erase(node);
    } else {
      backing_fds_[std::move(node)] = fd;
    }
  }

  void SetRawPassthroughId(std::shared_ptr<Node> node, uint32_t passthrough_id) {
    std::scoped_lock guard(backing_mu_);
    if (passthrough_id == 0) {
      raw_passthrough_ids_.erase(node);
    } else {
      raw_passthrough_ids_[std::move(node)] = passthrough_id;
    }
  }

  void SetCreateBackingFd(int fd) {
    std::scoped_lock guard(backing_mu_);
    create_backing_fd_ = fd;
  }

  uint32_t last_passthrough_id() const {
    return last_passthrough_id_.load(std::memory_order_acquire);
  }

  int fsyncdir_count() const { return fsyncdir_count_.load(std::memory_order_acquire); }

  testing::AssertionResult HandleCreate(const std::shared_ptr<Node>& dir_node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_create_in* create_in,
                                        const char* name) override {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (!dir) {
      return WriteDataFreeResponse(in_header, -ENOTDIR);
    }

    std::shared_ptr<File> node = fs().AddFileAt(dir, std::string(name));

    struct response {
      fuse_entry_out entry_out;
      fuse_open_out open_out;
    } response = {};
    node->PopulateEntry(response.entry_out);
    response.open_out.fh = GetNextFileHandle();

    int backing_fd = -1;
    {
      std::scoped_lock guard(backing_mu_);
      backing_fd = create_backing_fd_;
    }
    if (backing_fd >= 0) {
      if (auto early = RegisterPassthrough(in_header, backing_fd, &response.open_out)) {
        return *early;
      }
    }
    return WriteStructResponse(in_header, response);
  }

  testing::AssertionResult HandleOpen(const std::shared_ptr<Node>& node,
                                      const struct fuse_in_header& in_header,
                                      const struct fuse_open_in* open_in) override {
    struct fuse_open_out open_out = {};
    open_out.fh = GetNextFileHandle();
    int backing_fd = -1;
    uint32_t raw_passthrough_id = 0;
    {
      std::scoped_lock guard(backing_mu_);
      if (auto it = raw_passthrough_ids_.find(node); it != raw_passthrough_ids_.end()) {
        raw_passthrough_id = it->second;
      } else if (auto bit = backing_fds_.find(node); bit != backing_fds_.end()) {
        backing_fd = bit->second;
      }
    }
    if (raw_passthrough_id != 0) {
      open_out.padding = raw_passthrough_id;
    } else if (backing_fd >= 0) {
      if (auto early = RegisterPassthrough(in_header, backing_fd, &open_out)) {
        return *early;
      }
    }
    return WriteStructResponse(in_header, open_out);
  }

  testing::AssertionResult HandleFsync(const std::shared_ptr<Node>& node,
                                       const struct fuse_in_header& in_header,
                                       const struct fuse_fsync_in* fsync_in) override {
    if (in_header.opcode == FUSE_FSYNCDIR) {
      fsyncdir_count_.fetch_add(1, std::memory_order_release);
      return WriteAckResponse(in_header);
    }
    return PassthroughMmapServer::HandleFsync(node, in_header, fsync_in);
  }

 private:
  // Registers `backing_fd` via `FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2`, populating `open_out->padding`
  // and `last_passthrough_id_`. Returns `std::nullopt` on success, or an early `AssertionResult`
  // to return directly from the FUSE handler.
  std::optional<testing::AssertionResult> RegisterPassthrough(
      const struct fuse_in_header& in_header, int backing_fd, struct fuse_open_out* open_out) {
    int passthrough_id = ioctl(fuse_fd().get(), FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2, &backing_fd);
    if (passthrough_id < 0) {
      return WriteDataFreeResponse(in_header, -errno);
    }
    if (passthrough_id == 0) {
      if (testing::AssertionResult err = WriteDataFreeResponse(in_header, -EIO); !err) {
        return err;
      }
      return testing::AssertionFailure()
             << "FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2 unexpectedly returned 0";
    }
    open_out->padding = static_cast<uint32_t>(passthrough_id);
    last_passthrough_id_.store(open_out->padding, std::memory_order_release);
    return std::nullopt;
  }

  std::mutex backing_mu_;
  std::unordered_map<std::shared_ptr<Node>, int> backing_fds_ __TA_GUARDED(backing_mu_);
  std::unordered_map<std::shared_ptr<Node>, uint32_t> raw_passthrough_ids_
      __TA_GUARDED(backing_mu_);
  int create_backing_fd_ __TA_GUARDED(backing_mu_) = -1;
  std::atomic<uint32_t> last_passthrough_id_{0};
  std::atomic<int> fsyncdir_count_{0};
};

namespace {

fbl::unique_fd CreateFuseTestMemfd(const char* name, unsigned int flags, size_t size) {
  int fd = test_helper::MemFdCreate(name, flags);
  if (fd < 0) {
    return fbl::unique_fd();
  }
  fbl::unique_fd result(fd);
  if (size > 0 && ftruncate(result.get(), static_cast<off_t>(size)) != 0) {
    return fbl::unique_fd();
  }
  return result;
}

std::optional<test_helper::MemoryMappingExt> FindSmapsEntry(void* addr) {
  std::string smaps;
  if (!files::ReadFileToString("/proc/self/smaps", &smaps)) {
    return std::nullopt;
  }
  return test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(addr), smaps);
}

auto WithReadImpliesExec() {
  int orig_pers = personality(0xffffffff);
  EXPECT_THAT(orig_pers, SyscallSucceeds());
  if (orig_pers != -1) {
    EXPECT_THAT(personality(static_cast<unsigned long>(orig_pers) | READ_IMPLIES_EXEC),
                SyscallSucceeds());
  }
  return fit::defer([orig_pers] {
    if (orig_pers != -1) {
      EXPECT_THAT(personality(static_cast<unsigned long>(orig_pers)), SyscallSucceeds());
    }
  });
}

void ExpectNoExecMmap(int fd, size_t page_size, std::string_view expected_pathname) {
  for (int flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
    EXPECT_THAT(
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_EXEC, flags, fd, 0),
        SyscallResultIsErrno(EPERM));

    auto mapped = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, flags, fd, 0));
    auto smaps = FindSmapsEntry(mapped.mapping());
    ASSERT_TRUE(smaps.has_value());
    EXPECT_EQ(smaps->pathname, expected_pathname);
    EXPECT_FALSE(smaps->ContainsFlag("me"));
    EXPECT_THAT(mprotect(mapped.mapping(), page_size, PROT_READ | PROT_EXEC),
                SyscallFailsWithErrno(EACCES));
  }
  {
    auto restore_pers = WithReadImpliesExec();
    auto mapped = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED, fd, 0));
    auto smaps = FindSmapsEntry(mapped.mapping());
    ASSERT_TRUE(smaps.has_value());
    EXPECT_EQ(smaps->pathname, expected_pathname);
    EXPECT_EQ(smaps->perms, "r--s");
    EXPECT_FALSE(smaps->ContainsFlag("me"));
  }
}

struct MountedTmpfsBacking {
  test_helper::ScopedTempDir dir;
  test_helper::ScopedMount mount;
  fbl::unique_fd fd;
};

void CreateMountedTmpfsBacking(unsigned long mount_flags, size_t size, MountedTmpfsBacking* out) {
  out->mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("tmpfs", out->dir.path(), "tmpfs", mount_flags));
  std::string file_path = out->dir.path() + "/file";
  fbl::unique_fd rw_fd(open(file_path.c_str(), O_CREAT | O_RDWR, 0755));
  ASSERT_TRUE(rw_fd.is_valid()) << strerror(errno);
  ASSERT_THAT(ftruncate(rw_fd.get(), static_cast<off_t>(size)), SyscallSucceeds());
  out->fd.reset(open(file_path.c_str(), O_RDONLY));
  ASSERT_TRUE(out->fd.is_valid()) << strerror(errno);
}

void CreateMountedTmpfsBacking(unsigned long mount_flags, std::string_view contents,
                               MountedTmpfsBacking* out) {
  out->mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("tmpfs", out->dir.path(), "tmpfs", mount_flags));
  std::string file_path = out->dir.path() + "/file";
  ASSERT_TRUE(files::WriteFile(file_path, contents.data(), contents.size()));
  ASSERT_THAT(chmod(file_path.c_str(), 0755), SyscallSucceeds());
  out->fd.reset(open(file_path.c_str(), O_RDONLY));
  ASSERT_TRUE(out->fd.is_valid()) << strerror(errno);
}

void ExpectExecveFails(const std::string& path, int expected_errno) {
  test_helper::ForkHelper helper;
  helper.KillChildrenOnDestroy();
  helper.RunInForkedProcess([&] {
    ASSERT_THAT(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr), SyscallSucceeds());
    char* const argv[] = {const_cast<char*>(path.c_str()), nullptr};
    char* const envp[] = {nullptr};
    EXPECT_THAT(execve(path.c_str(), argv, envp), SyscallFailsWithErrno(expected_errno));
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

}  // namespace

TEST_F(FuseServerTest, PassthroughMemfdSealWrite) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::shared_ptr<File> pt_file;
  auto server = CreateAndMountPassthrough<DynamicPassthroughServer>([&](auto& s) {
    pt_file = s.fs().AddFileAtRoot("sealed_write");
    ASSERT_TRUE(pt_file);
    pt_file->SetSize(page_size);
    pt_file->SetPermissions(0666);
  });
  if (!server) {
    return;
  }

  fbl::unique_fd memfd = CreateFuseTestMemfd("fuse_seal_write", MFD_ALLOW_SEALING, page_size);
  ASSERT_TRUE(memfd.is_valid()) << strerror(errno);
  const char kInitial[] = "sealed-content";
  ASSERT_THAT(pwrite(memfd.get(), kInitial, sizeof(kInitial), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kInitial))));
  ASSERT_THAT(fcntl(memfd.get(), F_ADD_SEALS, F_SEAL_WRITE), SyscallSucceeds());
  server->SetBackingFd(pt_file, memfd.get());

  std::string pt_path = GetMountDir() + "/sealed_write";
  fbl::unique_fd rw_fd(open(pt_path.c_str(), O_RDWR));
  ASSERT_TRUE(rw_fd.is_valid()) << strerror(errno);

  // `F_SEAL_WRITE` must reject `write(2)` and writable shared mappings through an `O_RDWR` FUSE fd.
  const char kWriteByte = 'Z';
  EXPECT_THAT(write(rw_fd.get(), &kWriteByte, 1), SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED,
                                            rw_fd.get(), 0),
              SyscallResultIsErrno(EPERM));

  // `F_SEAL_WRITE` must also reject read-only `MAP_SHARED` mappings through an `O_RDWR` FUSE fd
  // (matching direct `memfd` semantics in Starnix).
  {
    auto ro_shared =
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED, rw_fd.get(), 0);
    if (test_helper::IsStarnix() || ro_shared.is_error()) {
      EXPECT_THAT(ro_shared, SyscallResultIsErrno(EPERM));
    } else {
      EXPECT_THAT(mprotect(ro_shared->mapping(), page_size, PROT_READ | PROT_WRITE),
                  SyscallFailsWithErrno(EACCES));
    }
  }

  // `MAP_PRIVATE` copy-on-write mapping still succeeds and does not mutate the sealed memfd.
  auto priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, rw_fd.get(), 0));
  EXPECT_STREQ(priv.as<const char>(), kInitial);
  priv.as<char>()[0] = 'X';
  char backing_buf[sizeof(kInitial)] = {};
  ASSERT_THAT(pread(memfd.get(), backing_buf, sizeof(backing_buf), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(backing_buf))));
  EXPECT_STREQ(backing_buf, kInitial);

  // Opening the FUSE file `O_RDONLY` allows a non-upgradable `PROT_READ | MAP_SHARED` mapping
  // even when the backing `memfd` is `O_RDWR` and `F_SEAL_WRITE`-sealed.
  fbl::unique_fd ro_fd(open(pt_path.c_str(), O_RDONLY));
  ASSERT_TRUE(ro_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED,
                                            ro_fd.get(), 0),
              SyscallResultIsErrno(EACCES));

  auto ro_fd_shared = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED, ro_fd.get(), 0));
  EXPECT_STREQ(ro_fd_shared.as<const char>(), kInitial);
  EXPECT_THAT(mprotect(ro_fd_shared.mapping(), page_size, PROT_READ | PROT_WRITE),
              SyscallFailsWithErrno(EACCES));

  auto smaps = FindSmapsEntry(ro_fd_shared.mapping());
  ASSERT_TRUE(smaps.has_value());
  EXPECT_EQ(smaps->pathname, pt_path);
  EXPECT_FALSE(smaps->ContainsFlag("mw"));
  EXPECT_FALSE(smaps->ContainsFlag("sh"));
}

TEST_F(FuseServerTest, PassthroughMemfdSealFutureWrite) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::shared_ptr<File> pt_file;
  auto server = CreateAndMountPassthrough<DynamicPassthroughServer>([&](auto& s) {
    pt_file = s.fs().AddFileAtRoot("sealed_future_write");
    ASSERT_TRUE(pt_file);
    pt_file->SetSize(page_size);
    pt_file->SetPermissions(0666);
  });
  if (!server) {
    return;
  }

  fbl::unique_fd memfd =
      CreateFuseTestMemfd("fuse_seal_future_write", MFD_ALLOW_SEALING, page_size);
  ASSERT_TRUE(memfd.is_valid()) << strerror(errno);
  const char kInitial[] = "future-write-sealed";
  ASSERT_THAT(pwrite(memfd.get(), kInitial, sizeof(kInitial), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(kInitial))));
  ASSERT_THAT(fcntl(memfd.get(), F_ADD_SEALS, F_SEAL_FUTURE_WRITE), SyscallSucceeds());
  server->SetBackingFd(pt_file, memfd.get());

  std::string pt_path = GetMountDir() + "/sealed_future_write";
  fbl::unique_fd rw_fd(open(pt_path.c_str(), O_RDWR));
  ASSERT_TRUE(rw_fd.is_valid()) << strerror(errno);

  // `F_SEAL_FUTURE_WRITE` rejects `write(2)` and `PROT_WRITE | MAP_SHARED` with `EPERM`.
  const char kWriteByte = 'Z';
  EXPECT_THAT(write(rw_fd.get(), &kWriteByte, 1), SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED,
                                            rw_fd.get(), 0),
              SyscallResultIsErrno(EPERM));

  // `F_SEAL_FUTURE_WRITE` allows `PROT_READ | MAP_SHARED`, omits `mw` in smaps, and rejects
  // `mprotect(PROT_WRITE)` with `EACCES`.
  auto ro_shared = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED, rw_fd.get(), 0));
  EXPECT_STREQ(ro_shared.as<const char>(), kInitial);

  auto smaps = FindSmapsEntry(ro_shared.mapping());
  ASSERT_TRUE(smaps.has_value());
  EXPECT_EQ(smaps->pathname, pt_path);
  EXPECT_FALSE(smaps->ContainsFlag("mw"));
  EXPECT_TRUE(smaps->ContainsFlag("sh"));
  EXPECT_TRUE(smaps->ContainsFlag("ms"));

  EXPECT_THAT(mprotect(ro_shared.mapping(), page_size, PROT_READ | PROT_WRITE),
              SyscallFailsWithErrno(EACCES));
  EXPECT_THAT(fcntl(memfd.get(), F_ADD_SEALS, F_SEAL_WRITE), SyscallSucceeds());
}

TEST_F(FuseServerTest, PassthroughMemfdWriteMappingBlocksSealWrite) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::shared_ptr<File> rw_node;
  std::shared_ptr<File> upgrade_node;
  std::shared_ptr<File> ro_node;
  std::shared_ptr<File> exec_seal_node;
  auto server = CreateAndMountPassthrough<DynamicPassthroughServer>([&](auto& s) {
    rw_node = s.fs().AddFileAtRoot("unsealed_rw");
    upgrade_node = s.fs().AddFileAtRoot("unsealed_upgrade");
    ro_node = s.fs().AddFileAtRoot("unsealed_ro");
    exec_seal_node = s.fs().AddFileAtRoot("unsealed_exec_seal");
    for (const auto& n : {rw_node, upgrade_node, ro_node, exec_seal_node}) {
      ASSERT_TRUE(n);
      n->SetSize(page_size);
      n->SetPermissions(0666);
    }
  });
  if (!server) {
    return;
  }

  // 1. Active `PROT_READ | PROT_WRITE, MAP_SHARED` through FUSE passthrough blocks
  // `F_ADD_SEALS(F_SEAL_WRITE)` with `EBUSY` until `munmap`.
  fbl::unique_fd memfd_rw = CreateFuseTestMemfd("fuse_busy_rw", MFD_ALLOW_SEALING, page_size);
  ASSERT_TRUE(memfd_rw.is_valid()) << strerror(errno);
  server->SetBackingFd(rw_node, memfd_rw.get());

  fbl::unique_fd fuse_rw_fd(open((GetMountDir() + "/unsealed_rw").c_str(), O_RDWR));
  ASSERT_TRUE(fuse_rw_fd.is_valid()) << strerror(errno);
  auto rw_map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED, fuse_rw_fd.get(), 0));
  EXPECT_THAT(fcntl(memfd_rw.get(), F_ADD_SEALS, F_SEAL_WRITE), SyscallFailsWithErrno(EBUSY));
  memcpy(rw_map.mapping(), "mutated", 8);
  rw_map.Unmap();
  ASSERT_THAT(fcntl(memfd_rw.get(), F_ADD_SEALS, F_SEAL_WRITE), SyscallSucceeds());

  char buf[8] = {};
  ASSERT_THAT(pread(memfd_rw.get(), buf, sizeof(buf), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(buf))));
  EXPECT_STREQ(buf, "mutated");

  // 2. Active `PROT_READ, MAP_SHARED` on an `O_RDWR` FUSE passthrough fd is upgradable via
  // `mprotect(PROT_WRITE)`, so it also blocks `F_SEAL_WRITE` with `EBUSY` until `munmap`, while
  // allowing `F_SEAL_FUTURE_WRITE` and subsequent `mprotect(PROT_WRITE)` on the pre-seal mapping.
  fbl::unique_fd memfd_up = CreateFuseTestMemfd("fuse_busy_up", MFD_ALLOW_SEALING, page_size);
  ASSERT_TRUE(memfd_up.is_valid()) << strerror(errno);
  server->SetBackingFd(upgrade_node, memfd_up.get());

  fbl::unique_fd fuse_up_fd(open((GetMountDir() + "/unsealed_upgrade").c_str(), O_RDWR));
  ASSERT_TRUE(fuse_up_fd.is_valid()) << strerror(errno);
  auto up_map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ, MAP_SHARED, fuse_up_fd.get(), 0));
  EXPECT_THAT(fcntl(memfd_up.get(), F_ADD_SEALS, F_SEAL_WRITE), SyscallFailsWithErrno(EBUSY));
  ASSERT_THAT(fcntl(memfd_up.get(), F_ADD_SEALS, F_SEAL_FUTURE_WRITE), SyscallSucceeds());
  ASSERT_THAT(mprotect(up_map.mapping(), page_size, PROT_READ | PROT_WRITE), SyscallSucceeds());
  memcpy(up_map.mapping(), "upgrade", 8);
  up_map.Unmap();
  ASSERT_THAT(fcntl(memfd_up.get(), F_ADD_SEALS, F_SEAL_WRITE), SyscallSucceeds());

  memset(buf, 0, sizeof(buf));
  ASSERT_THAT(pread(memfd_up.get(), buf, sizeof(buf), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(buf))));
  EXPECT_STREQ(buf, "upgrade");

  // 3. Active `PROT_READ, MAP_SHARED` on an `O_RDONLY` FUSE passthrough fd cannot be upgraded to
  // writable and must NOT block `F_SEAL_WRITE`.
  fbl::unique_fd memfd_ro = CreateFuseTestMemfd("fuse_ro_seal", MFD_ALLOW_SEALING, page_size);
  ASSERT_TRUE(memfd_ro.is_valid()) << strerror(errno);
  server->SetBackingFd(ro_node, memfd_ro.get());

  fbl::unique_fd fuse_ro_fd(open((GetMountDir() + "/unsealed_ro").c_str(), O_RDONLY));
  ASSERT_TRUE(fuse_ro_fd.is_valid()) << strerror(errno);
  auto ro_map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ, MAP_SHARED, fuse_ro_fd.get(), 0));
  EXPECT_THAT(mprotect(ro_map.mapping(), page_size, PROT_READ | PROT_WRITE),
              SyscallFailsWithErrno(EACCES));
  EXPECT_THAT(fcntl(memfd_ro.get(), F_ADD_SEALS, F_SEAL_WRITE), SyscallSucceeds());

  // 4. `F_ADD_SEALS(F_SEAL_EXEC)` on an executable backing memfd implies `F_SEAL_WRITE`, so an
  // active writable FUSE passthrough mapping blocks it with `EBUSY` until `munmap`, after which
  // passthrough `write(2)` and `MAP_SHARED | PROT_WRITE` fail with `EPERM`.
  fbl::unique_fd memfd_exec =
      CreateFuseTestMemfd("fuse_busy_exec", MFD_EXEC | MFD_ALLOW_SEALING, page_size);
  if (!memfd_exec.is_valid() && errno == EINVAL && !test_helper::IsStarnix()) {
    memfd_exec = CreateFuseTestMemfd("fuse_busy_exec", MFD_ALLOW_SEALING, page_size);
  }
  ASSERT_TRUE(memfd_exec.is_valid()) << strerror(errno);
  server->SetBackingFd(exec_seal_node, memfd_exec.get());

  fbl::unique_fd fuse_exec_fd(open((GetMountDir() + "/unsealed_exec_seal").c_str(), O_RDWR));
  ASSERT_TRUE(fuse_exec_fd.is_valid()) << strerror(errno);
  auto exec_map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED, fuse_exec_fd.get(), 0));
  int seal_res = fcntl(memfd_exec.get(), F_ADD_SEALS, F_SEAL_EXEC);
  const int seal_errno = errno;
  if (seal_res != -1 || seal_errno != EINVAL || test_helper::IsStarnix()) {
    EXPECT_EQ(seal_res, -1);
    EXPECT_EQ(seal_errno, EBUSY) << strerror(seal_errno);
    exec_map.Unmap();
    ASSERT_THAT(fcntl(memfd_exec.get(), F_ADD_SEALS, F_SEAL_EXEC), SyscallSucceeds());

    const char kWriteByte = 'Z';
    EXPECT_THAT(write(fuse_exec_fd.get(), &kWriteByte, 1), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE,
                                              MAP_SHARED, fuse_exec_fd.get(), 0),
                SyscallResultIsErrno(EPERM));
  }
}

TEST_F(FuseServerTest, PassthroughMmapOpenFlagCombinations) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::shared_ptr<File> ro_back_node;
  std::shared_ptr<File> wo_back_node;
  std::shared_ptr<File> closed_back_node;
  auto server = CreateAndMountPassthrough<DynamicPassthroughServer>([&](auto& s) {
    ro_back_node = s.fs().AddFileAtRoot("ro_backing");
    wo_back_node = s.fs().AddFileAtRoot("wo_backing");
    closed_back_node = s.fs().AddFileAtRoot("closed_backing");
    for (const auto& n : {ro_back_node, wo_back_node, closed_back_node}) {
      ASSERT_TRUE(n);
      n->SetSize(page_size);
      n->SetPermissions(0666);
    }
  });
  if (!server) {
    return;
  }

  test_helper::ScopedTempDir backing_dir;
  std::string backing_path = backing_dir.path() + "/backing";
  {
    fbl::unique_fd init_fd(open(backing_path.c_str(), O_CREAT | O_RDWR, 0666));
    ASSERT_TRUE(init_fd.is_valid()) << strerror(errno);
    ASSERT_THAT(ftruncate(init_fd.get(), static_cast<off_t>(page_size)), SyscallSucceeds());
    ASSERT_THAT(pwrite(init_fd.get(), "backing", 8, 0), SyscallSucceedsWithValue(8));
  }

  // 1. `O_RDWR` FUSE fd backed by an `O_RDONLY` backing fd.
  fbl::unique_fd ro_backing_fd(open(backing_path.c_str(), O_RDONLY));
  ASSERT_TRUE(ro_backing_fd.is_valid()) << strerror(errno);
  server->SetBackingFd(ro_back_node, ro_backing_fd.get());

  fbl::unique_fd fuse_rw_over_ro(open((GetMountDir() + "/ro_backing").c_str(), O_RDWR));
  ASSERT_TRUE(fuse_rw_over_ro.is_valid()) << strerror(errno);
  char read_buf[8] = {};
  EXPECT_THAT(read(fuse_rw_over_ro.get(), read_buf, sizeof(read_buf)), SyscallSucceedsWithValue(8));
  EXPECT_STREQ(read_buf, "backing");
  EXPECT_THAT(write(fuse_rw_over_ro.get(), "nope", 4), SyscallFailsWithErrno(EBADF));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED,
                                            fuse_rw_over_ro.get(), 0),
              SyscallResultIsErrno(EACCES));

  auto ro_shared = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ, MAP_SHARED, fuse_rw_over_ro.get(), 0));
  EXPECT_STREQ(ro_shared.as<const char>(), "backing");
  EXPECT_THAT(mprotect(ro_shared.mapping(), page_size, PROT_READ | PROT_WRITE),
              SyscallFailsWithErrno(EACCES));
  auto smaps = FindSmapsEntry(ro_shared.mapping());
  ASSERT_TRUE(smaps.has_value());
  EXPECT_FALSE(smaps->ContainsFlag("mw"));

  auto priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fuse_rw_over_ro.get(), 0));
  priv.as<char>()[0] = 'Z';
  char check_buf[8] = {};
  ASSERT_THAT(pread(ro_backing_fd.get(), check_buf, sizeof(check_buf), 0),
              SyscallSucceedsWithValue(8));
  EXPECT_STREQ(check_buf, "backing");

  // 2. `O_RDWR` FUSE fd backed by an `O_WRONLY` backing fd fails `read` with `EBADF` and `mmap`
  // with `EACCES`, while allowing `write`.
  fbl::unique_fd wo_backing_fd(open(backing_path.c_str(), O_WRONLY));
  ASSERT_TRUE(wo_backing_fd.is_valid()) << strerror(errno);
  server->SetBackingFd(wo_back_node, wo_backing_fd.get());

  fbl::unique_fd fuse_rw_over_wo(open((GetMountDir() + "/wo_backing").c_str(), O_RDWR));
  ASSERT_TRUE(fuse_rw_over_wo.is_valid()) << strerror(errno);
  EXPECT_THAT(read(fuse_rw_over_wo.get(), read_buf, sizeof(read_buf)),
              SyscallFailsWithErrno(EBADF));
  EXPECT_THAT(write(fuse_rw_over_wo.get(), "written", 8), SyscallSucceedsWithValue(8));
  memset(check_buf, 0, sizeof(check_buf));
  ASSERT_THAT(pread(ro_backing_fd.get(), check_buf, sizeof(check_buf), 0),
              SyscallSucceedsWithValue(8));
  EXPECT_STREQ(check_buf, "written");
  for (int prot : {PROT_NONE, PROT_READ, PROT_WRITE}) {
    SCOPED_TRACE(prot);
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, prot, MAP_SHARED,
                                              fuse_rw_over_wo.get(), 0),
                SyscallResultIsErrno(EACCES));
  }
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_PRIVATE,
                                            fuse_rw_over_wo.get(), 0),
              SyscallResultIsErrno(EACCES));

  // 3. Backing fd closed before `mmap` (weak passthrough handle expired) fails with `ENODEV`.
  fbl::unique_fd transient_backing(open(backing_path.c_str(), O_RDWR));
  ASSERT_TRUE(transient_backing.is_valid()) << strerror(errno);
  server->SetBackingFd(closed_back_node, transient_backing.get());
  auto clear_closed_backing = fit::defer([&] { server->SetBackingFd(closed_back_node, -1); });

  const uint32_t prev_closed_pt_id = server->last_passthrough_id();
  fbl::unique_fd fuse_closed_backing(open((GetMountDir() + "/closed_backing").c_str(), O_RDWR));
  ASSERT_TRUE(fuse_closed_backing.is_valid()) << strerror(errno);
  ASSERT_NE(server->last_passthrough_id(), prev_closed_pt_id);
  {
    auto active_map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, page_size, PROT_READ, MAP_SHARED, fuse_closed_backing.get(), 0));
    EXPECT_STREQ(active_map.as<const char>(), "written");
  }
  clear_closed_backing.call();
  transient_backing.reset();
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED,
                                            fuse_closed_backing.get(), 0),
              SyscallResultIsErrno(ENODEV));
}

TEST_F(FuseServerTest, PassthroughExecAndBackingNoExecChecks) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::string exe_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/exe", &exe_contents));

  std::shared_ptr<File> mount_noexec_node;
  std::shared_ptr<File> remount_noexec_node;
  std::shared_ptr<File> mount_exec_node;
  auto server = CreateAndMountPassthrough<DynamicPassthroughServer>([&](auto& s) {
    mount_noexec_node = s.fs().AddFileAtRoot("mount_noexec");
    remount_noexec_node = s.fs().AddFileAtRoot("remount_noexec");
    mount_exec_node = s.fs().AddFileAtRoot("mount_exec");
    for (const auto& n : {mount_noexec_node, remount_noexec_node, mount_exec_node}) {
      ASSERT_TRUE(n);
      n->SetSize(page_size);
      n->SetPermissions(0755);
    }
    mount_noexec_node->SetSize(exe_contents.size());
  });
  if (!server) {
    return;
  }

  // 1. Backing file on an `MS_NOEXEC` tmpfs mount exposed through an exec-allowed FUSE mount.
  MountedTmpfsBacking noexec_backing;
  ASSERT_NO_FATAL_FAILURE(CreateMountedTmpfsBacking(MS_NOEXEC, exe_contents, &noexec_backing));
  server->SetBackingFd(mount_noexec_node, noexec_backing.fd.get());

  std::string mount_noexec_fuse_path = GetMountDir() + "/mount_noexec";
  fbl::unique_fd mount_noexec_fd(open(mount_noexec_fuse_path.c_str(), O_RDONLY));
  ASSERT_TRUE(mount_noexec_fd.is_valid()) << strerror(errno);
  ASSERT_NO_FATAL_FAILURE(
      ExpectNoExecMmap(mount_noexec_fd.get(), page_size, mount_noexec_fuse_path));
  mount_noexec_fd.reset();
  ASSERT_NO_FATAL_FAILURE(ExpectExecveFails(mount_noexec_fuse_path, EACCES));

  // 2. Backing file on an exec-allowed tmpfs mount remounted `MS_REMOUNT | MS_NOEXEC`:
  // pre-remount `PROT_READ | PROT_EXEC` mappings preserve `me` and `mprotect(PROT_READ)` ->
  // `mprotect(PROT_READ | PROT_EXEC)` across the remount, while fresh post-remount `PROT_READ`
  // mappings omit `me` and reject `mprotect(PROT_READ | PROT_EXEC)` with `EACCES`, and fresh
  // `mmap(PROT_READ | PROT_EXEC)` fails with `EPERM`.
  MountedTmpfsBacking remount_backing;
  ASSERT_NO_FATAL_FAILURE(CreateMountedTmpfsBacking(0, page_size, &remount_backing));
  server->SetBackingFd(remount_noexec_node, remount_backing.fd.get());

  fbl::unique_fd remount_fd(open((GetMountDir() + "/remount_noexec").c_str(), O_RDONLY));
  ASSERT_TRUE(remount_fd.is_valid()) << strerror(errno);
  auto pre_shared_exec = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_EXEC, MAP_SHARED, remount_fd.get(), 0));
  auto pre_private_exec = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_EXEC, MAP_PRIVATE, remount_fd.get(), 0));
  for (const auto& [label, addr] : {std::pair{"MAP_SHARED", pre_shared_exec.mapping()},
                                    std::pair{"MAP_PRIVATE", pre_private_exec.mapping()}}) {
    SCOPED_TRACE(label);
    auto smaps = FindSmapsEntry(addr);
    ASSERT_TRUE(smaps.has_value());
    EXPECT_TRUE(smaps->ContainsFlag("me"));
  }
  ASSERT_THAT(
      mount(nullptr, remount_backing.dir.path().c_str(), nullptr, MS_REMOUNT | MS_NOEXEC, nullptr),
      SyscallSucceeds());
  for (const auto& [label, addr] : {std::pair{"MAP_SHARED", pre_shared_exec.mapping()},
                                    std::pair{"MAP_PRIVATE", pre_private_exec.mapping()}}) {
    SCOPED_TRACE(label);
    auto smaps = FindSmapsEntry(addr);
    ASSERT_TRUE(smaps.has_value());
    EXPECT_TRUE(smaps->ContainsFlag("me"));
    ASSERT_THAT(mprotect(addr, page_size, PROT_READ), SyscallSucceeds());
    smaps = FindSmapsEntry(addr);
    ASSERT_TRUE(smaps.has_value());
    EXPECT_TRUE(smaps->ContainsFlag("me"));
    ASSERT_THAT(mprotect(addr, page_size, PROT_READ | PROT_EXEC), SyscallSucceeds());
  }
  for (int flags : {MAP_SHARED, MAP_PRIVATE}) {
    SCOPED_TRACE(flags == MAP_SHARED ? "MAP_SHARED" : "MAP_PRIVATE");
    auto fresh_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, flags, remount_fd.get(), 0));
    auto smaps = FindSmapsEntry(fresh_ro.mapping());
    ASSERT_TRUE(smaps.has_value());
    EXPECT_FALSE(smaps->ContainsFlag("me"));
    EXPECT_THAT(mprotect(fresh_ro.mapping(), page_size, PROT_READ | PROT_EXEC),
                SyscallFailsWithErrno(EACCES));
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_EXEC, flags,
                                              remount_fd.get(), 0),
                SyscallResultIsErrno(EPERM));
  }

  // 3. Positive control: backing file on an exec-allowed tmpfs mount exposed through an
  // exec-allowed FUSE mount supports `PROT_EXEC`, `mprotect(PROT_EXEC)`, and `READ_IMPLIES_EXEC`.
  MountedTmpfsBacking exec_backing;
  ASSERT_NO_FATAL_FAILURE(CreateMountedTmpfsBacking(0, page_size, &exec_backing));
  server->SetBackingFd(mount_exec_node, exec_backing.fd.get());

  fbl::unique_fd mount_exec_fd(open((GetMountDir() + "/mount_exec").c_str(), O_RDONLY));
  ASSERT_TRUE(mount_exec_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_EXEC, MAP_SHARED,
                                            mount_exec_fd.get(), 0),
              SyscallResultIsOk());
  {
    auto mapped = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, page_size, PROT_READ, MAP_SHARED, mount_exec_fd.get(), 0));
    auto smaps = FindSmapsEntry(mapped.mapping());
    ASSERT_TRUE(smaps.has_value());
    EXPECT_TRUE(smaps->ContainsFlag("me"));
    EXPECT_THAT(mprotect(mapped.mapping(), page_size, PROT_READ | PROT_EXEC), SyscallSucceeds());
  }
  {
    auto restore_pers = WithReadImpliesExec();
    auto mapped = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, page_size, PROT_READ, MAP_SHARED, mount_exec_fd.get(), 0));
    auto smaps = FindSmapsEntry(mapped.mapping());
    ASSERT_TRUE(smaps.has_value());
    EXPECT_EQ(smaps->perms, "r-xs");
    EXPECT_TRUE(smaps->ContainsFlag("me"));
  }
}

TEST_F(FuseServerTest, PassthroughNoExecFuseMount) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::string exe_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/exe", &exe_contents));

  std::shared_ptr<File> pt_file;
  // Mount FUSE itself with `MS_NOEXEC` while the backing file is executable.
  auto server = CreateAndMountPassthrough<DynamicPassthroughServer>(
      [&](auto& s) {
        pt_file = s.fs().AddFileAtRoot("exec_backing");
        ASSERT_TRUE(pt_file);
        pt_file->SetSize(exe_contents.size());
        pt_file->SetPermissions(0755);
      },
      MS_NOEXEC);
  if (!server) {
    return;
  }

  MountedTmpfsBacking exec_backing;
  ASSERT_NO_FATAL_FAILURE(CreateMountedTmpfsBacking(0, exe_contents, &exec_backing));
  server->SetBackingFd(pt_file, exec_backing.fd.get());

  std::string pt_path = GetMountDir() + "/exec_backing";
  fbl::unique_fd fd(open(pt_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  ASSERT_NO_FATAL_FAILURE(ExpectNoExecMmap(fd.get(), page_size, pt_path));
  fd.reset();
  ASSERT_NO_FATAL_FAILURE(ExpectExecveFails(pt_path, EACCES));
}

TEST_F(FuseServerTest, PassthroughClosedBackingPreservesActiveExecMapping) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::shared_ptr<File> pt_file;
  auto server = CreateAndMountPassthrough<DynamicPassthroughServer>([&](auto& s) {
    pt_file = s.fs().AddFileAtRoot("active_exec");
    ASSERT_TRUE(pt_file);
    pt_file->SetSize(page_size);
    pt_file->SetPermissions(0755);
  });
  if (!server) {
    return;
  }

  fbl::unique_fd backing_fd = CreateFuseTestMemfd("fuse_active_exec", MFD_EXEC, page_size);
  if (!backing_fd.is_valid() && errno == EINVAL && !test_helper::IsStarnix()) {
    backing_fd = CreateFuseTestMemfd("fuse_active_exec", 0, page_size);
  }
  ASSERT_TRUE(backing_fd.is_valid()) << strerror(errno);
  server->SetBackingFd(pt_file, backing_fd.get());

  std::string pt_path = GetMountDir() + "/active_exec";
  fbl::unique_fd fuse_fd(open(pt_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fuse_fd.is_valid()) << strerror(errno);

  auto exec_priv = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_EXEC, MAP_PRIVATE, fuse_fd.get(), 0));
  auto exec_shared = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_EXEC, MAP_SHARED, fuse_fd.get(), 0));
  auto ro_priv = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_PRIVATE, fuse_fd.get(), 0));

  // Close the daemon's backing fd after creating the mappings.
  server->SetBackingFd(pt_file, -1);
  backing_fd.reset();

  // Active executable mappings must keep `me` in `/proc/self/smaps` and allow toggling
  // `mprotect(PROT_READ)` -> `mprotect(PROT_READ | PROT_EXEC)`.
  for (const auto& [label, addr] : {std::pair{"MAP_PRIVATE", exec_priv.mapping()},
                                    std::pair{"MAP_SHARED", exec_shared.mapping()}}) {
    SCOPED_TRACE(label);
    auto smaps = FindSmapsEntry(addr);
    ASSERT_TRUE(smaps.has_value());
    EXPECT_TRUE(smaps->ContainsFlag("me"));

    ASSERT_THAT(mprotect(addr, page_size, PROT_READ), SyscallSucceeds());
    smaps = FindSmapsEntry(addr);
    ASSERT_TRUE(smaps.has_value());
    EXPECT_TRUE(smaps->ContainsFlag("me"));

    EXPECT_THAT(mprotect(addr, page_size, PROT_READ | PROT_EXEC), SyscallSucceeds());
  }

  // A non-executable mapping whose backing fd expired cannot upgrade to `PROT_EXEC`.
  {
    auto smaps = FindSmapsEntry(ro_priv.mapping());
    ASSERT_TRUE(smaps.has_value());
    EXPECT_FALSE(smaps->ContainsFlag("me"));
    EXPECT_THAT(mprotect(ro_priv.mapping(), page_size, PROT_READ | PROT_EXEC),
                SyscallFailsWithErrno(EACCES));
  }
}

TEST_F(FuseServerTest, PassthroughRejectsUnsupportedBackingFds) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  std::shared_ptr<File> pt_file;
  std::shared_ptr<File> plain_file;
  std::shared_ptr<Directory> pt_dir;
  auto server = CreateAndMountPassthrough<DynamicPassthroughServer>([&](auto& s) {
    pt_file = s.fs().AddFileAtRoot("pt_file");
    plain_file = s.fs().AddFileAtRoot("plain_file");
    pt_dir = s.fs().AddDirAtRoot("pt_dir");
    ASSERT_TRUE(pt_dir);
    for (const auto& n : {pt_file, plain_file}) {
      ASSERT_TRUE(n);
      n->SetSize(page_size);
      n->SetPermissions(0666);
    }
  });
  if (!server) {
    return;
  }

  fbl::unique_fd backing_fd = CreateFuseTestMemfd("fuse_nested_base", 0, page_size);
  ASSERT_TRUE(backing_fd.is_valid()) << strerror(errno);
  server->SetBackingFd(pt_file, backing_fd.get());

  fbl::unique_fd pt_fuse_fd(open((GetMountDir() + "/pt_file").c_str(), O_RDWR));
  ASSERT_TRUE(pt_fuse_fd.is_valid()) << strerror(errno);
  fbl::unique_fd plain_fuse_fd(open((GetMountDir() + "/plain_file").c_str(), O_RDWR));
  ASSERT_TRUE(plain_fuse_fd.is_valid()) << strerror(errno);

  // A FUSE daemon returning a valid regular-file `passthrough_fh` on `FUSE_OPENDIR` must not
  // attach passthrough to the directory fd (so `mmap()` fails with `ENODEV` and `fsync()` still
  // reaches `FUSE_FSYNCDIR`) and must remove the registration entry so it cannot be reused on a
  // subsequent regular-file open.
  {
    server->SetBackingFd(pt_dir, backing_fd.get());
    auto clear_dir_backing = fit::defer([&] { server->SetBackingFd(pt_dir, -1); });
    const uint32_t prev_passthrough_id = server->last_passthrough_id();
    fbl::unique_fd pt_dir_fd(open((GetMountDir() + "/pt_dir").c_str(), O_RDONLY | O_DIRECTORY));
    ASSERT_TRUE(pt_dir_fd.is_valid()) << strerror(errno);
    const uint32_t dir_passthrough_id = server->last_passthrough_id();
    ASSERT_NE(dir_passthrough_id, 0u);
    ASSERT_NE(dir_passthrough_id, prev_passthrough_id);

    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED,
                                              pt_dir_fd.get(), 0),
                SyscallResultIsErrno(ENODEV));

    int fsyncdir_before = server->fsyncdir_count();
    ASSERT_THAT(fsync(pt_dir_fd.get()), SyscallSucceeds());
    EXPECT_EQ(server->fsyncdir_count(), fsyncdir_before + 1);

    server->SetRawPassthroughId(plain_file, dir_passthrough_id);
    auto clear_raw_id = fit::defer([&] { server->SetRawPassthroughId(plain_file, 0); });
    fbl::unique_fd reused_fd(open((GetMountDir() + "/plain_file").c_str(), O_RDWR));
    ASSERT_TRUE(reused_fd.is_valid()) << strerror(errno);
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED,
                                              reused_fd.get(), 0),
                SyscallResultIsErrno(ENODEV));
  }

  // A FUSE daemon returning a valid regular-file `passthrough_fh` on `FUSE_CREATE` must also have
  // its registration entry drained by `FuseNode::mknod()` (since Starnix releases the handle
  // returned by `FUSE_CREATE` without constructing a `FuseFileObject`), so it cannot be reused on
  // a subsequent regular-file open.
  {
    server->SetCreateBackingFd(backing_fd.get());
    auto clear_create_backing = fit::defer([&] { server->SetCreateBackingFd(-1); });
    const uint32_t prev_passthrough_id = server->last_passthrough_id();
    fbl::unique_fd created_fd(
        open((GetMountDir() + "/created_pt_file").c_str(), O_CREAT | O_EXCL | O_RDWR, 0666));
    ASSERT_TRUE(created_fd.is_valid()) << strerror(errno);
    const uint32_t create_passthrough_id = server->last_passthrough_id();
    ASSERT_NE(create_passthrough_id, 0u);
    ASSERT_NE(create_passthrough_id, prev_passthrough_id);

    server->SetRawPassthroughId(plain_file, create_passthrough_id);
    auto clear_raw_id = fit::defer([&] { server->SetRawPassthroughId(plain_file, 0); });
    fbl::unique_fd reused_fd(open((GetMountDir() + "/plain_file").c_str(), O_RDWR));
    ASSERT_TRUE(reused_fd.is_valid()) << strerror(errno);
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED,
                                              reused_fd.get(), 0),
                SyscallResultIsErrno(ENODEV));
  }

  auto expect_rejected = [&](const char* label, int fd) {
    SCOPED_TRACE(label);
    EXPECT_THAT(ioctl(server->fuse_fd().get(), FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2, &fd),
                SyscallFailsWithErrno(EINVAL));
  };

  // Nested FUSE files (passthrough and non-passthrough) and `/dev/fuse`.
  expect_rejected("nested_passthrough_fuse", pt_fuse_fd.get());
  expect_rejected("nested_plain_fuse", plain_fuse_fd.get());
  expect_rejected("dev_fuse", server->fuse_fd().get());

  // Non-regular files: pipe, directory, and block device (`/dev/loopN`).
  test_helper::ScopedPipe pipe;
  expect_rejected("pipe", pipe.ReadSide().get());

  {
    test_helper::ScopedTempDir temp_dir;
    {
      fbl::unique_fd dir_fd(open(temp_dir.path().c_str(), O_RDONLY | O_DIRECTORY));
      ASSERT_TRUE(dir_fd.is_valid()) << strerror(errno);
      expect_rejected("directory", dir_fd.get());
    }

    // `O_PATH` fd is rejected with `EBADF` before inspecting the backing file.
    {
      std::string opath_file = temp_dir.path() + "/opath_file";
      ASSERT_TRUE(files::WriteFile(opath_file, "opath"));
      fbl::unique_fd path_fd(open(opath_file.c_str(), O_PATH));
      ASSERT_TRUE(path_fd.is_valid()) << strerror(errno);
      int raw_path_fd = path_fd.get();
      EXPECT_THAT(ioctl(server->fuse_fd().get(), FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2, &raw_path_fd),
                  SyscallFailsWithErrno(EBADF));
    }
  }

  {
    auto loop_dev = test_helper::ScopedLoopDevice::Create(backing_fd.get());
    if (loop_dev.is_ok()) {
      fbl::unique_fd loop_fd(open(loop_dev->path().c_str(), O_RDWR));
      ASSERT_TRUE(loop_fd.is_valid()) << strerror(errno);
      expect_rejected("loop_device", loop_fd.get());
    } else if (test_helper::IsStarnix() ||
               (loop_dev.error_value() != EACCES && loop_dev.error_value() != ENOENT &&
                loop_dev.error_value() != EPERM)) {
      ADD_FAILURE() << "ScopedLoopDevice::Create failed: " << strerror(loop_dev.error_value());
    }
  }

  // Stacked filesystem (`overlay`): regular file with `stack_depth() > 0`.
  {
    test_helper::ScopedTempDir overlay_base_dir;
    auto base_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount("tmpfs", overlay_base_dir.path(), "tmpfs"));
    std::string lower_dir = overlay_base_dir.path() + "/lower";
    std::string upper_dir = overlay_base_dir.path() + "/upper";
    std::string work_dir = overlay_base_dir.path() + "/work";
    std::string merged_dir = overlay_base_dir.path() + "/merged";
    ASSERT_THAT(mkdir(lower_dir.c_str(), 0700), SyscallSucceeds());
    ASSERT_THAT(mkdir(upper_dir.c_str(), 0700), SyscallSucceeds());
    ASSERT_THAT(mkdir(work_dir.c_str(), 0700), SyscallSucceeds());
    ASSERT_THAT(mkdir(merged_dir.c_str(), 0700), SyscallSucceeds());
    ASSERT_TRUE(files::WriteFile(lower_dir + "/stacked_file", "stacked"));

    std::string overlay_opts =
        fxl::StringPrintf("lowerdir=%s,upperdir=%s,workdir=%s", lower_dir.c_str(),
                          upper_dir.c_str(), work_dir.c_str());
    auto overlay_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount("overlay", merged_dir, "overlay", 0, overlay_opts.c_str()));

    fbl::unique_fd overlay_fd(open((merged_dir + "/stacked_file").c_str(), O_RDONLY));
    ASSERT_TRUE(overlay_fd.is_valid()) << strerror(errno);
    expect_rejected("overlayfs", overlay_fd.get());
  }

  // Non-seekable regular file (`tracefs`'s `trace_marker`): `S_ISREG` is true while
  // `is_seekable()` is false (`lseek` fails with `ESPIPE`).
  {
    test_helper::ScopedTempDir tracefs_dir;
    auto tracefs_mount = test_helper::ScopedMount::Mount("tracefs", tracefs_dir.path(), "tracefs",
                                                         MS_NODEV, nullptr);
    if (tracefs_mount.is_ok()) {
      fbl::unique_fd trace_marker_fd(
          open((tracefs_dir.path() + "/trace_marker").c_str(), O_WRONLY));
      ASSERT_TRUE(trace_marker_fd.is_valid()) << strerror(errno);
      struct stat st = {};
      ASSERT_THAT(fstat(trace_marker_fd.get(), &st), SyscallSucceeds());
      ASSERT_TRUE(S_ISREG(st.st_mode));
      ASSERT_THAT(lseek(trace_marker_fd.get(), 0, SEEK_CUR), SyscallFailsWithErrno(ESPIPE));
      expect_rejected("trace_marker", trace_marker_fd.get());
    } else if (test_helper::IsStarnix()) {
      ADD_FAILURE() << "Mount tracefs failed: " << strerror(tracefs_mount.error_value());
    }
  }

  // Seekless regular file (`/proc/kmsg`): `S_ISREG` and `is_seekable()` are true while
  // `has_persistent_offsets()` is false.
  {
    fbl::unique_fd kmsg_fd(open("/proc/kmsg", O_RDONLY | O_NONBLOCK));
    if (kmsg_fd.is_valid()) {
      struct stat st = {};
      ASSERT_THAT(fstat(kmsg_fd.get(), &st), SyscallSucceeds());
      ASSERT_TRUE(S_ISREG(st.st_mode));
      ASSERT_THAT(lseek(kmsg_fd.get(), 0, SEEK_CUR), SyscallSucceedsWithValue(0));
      expect_rejected("proc_kmsg", kmsg_fd.get());
    } else if (test_helper::IsStarnix()) {
      ADD_FAILURE() << "open(/proc/kmsg) failed: " << strerror(errno);
    }
  }

  // Regular pseudo-file (`/proc/self/attr/current`): `S_ISREG`, `is_seekable()`, and
  // `has_persistent_offsets()` are true while `writes_update_seek_offset()` is false.
  {
    fbl::unique_fd attr_fd(open("/proc/self/attr/current", O_RDONLY));
    if (attr_fd.is_valid()) {
      struct stat st = {};
      ASSERT_THAT(fstat(attr_fd.get(), &st), SyscallSucceeds());
      ASSERT_TRUE(S_ISREG(st.st_mode));
      ASSERT_THAT(lseek(attr_fd.get(), 0, SEEK_CUR), SyscallSucceedsWithValue(0));
      expect_rejected("proc_attr_current", attr_fd.get());
    } else if (test_helper::IsStarnix()) {
      ADD_FAILURE() << "open(/proc/self/attr/current) failed: " << strerror(errno);
    }
  }
}

TEST_F(FuseServerTest, PassthroughExecWriteGuardEtxtbsy) {
  std::string exe_contents;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/exe", &exe_contents));

  std::shared_ptr<File> pt_file;
  auto server = CreateAndMountPassthrough<DynamicPassthroughServer>([&](auto& s) {
    pt_file = s.fs().AddFileAtRoot("exe_copy");
    ASSERT_TRUE(pt_file);
    pt_file->SetSize(exe_contents.size());
    pt_file->SetPermissions(0755);
  });
  if (!server) {
    return;
  }

  test_helper::ScopedTempDir exec_dir;
  auto exec_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount("tmpfs", exec_dir.path(), "tmpfs"));

  std::string backing_path = exec_dir.path() + "/exe_copy";
  ASSERT_TRUE(files::WriteFile(backing_path, exe_contents));
  ASSERT_THAT(chmod(backing_path.c_str(), 0755), SyscallSucceeds());

  std::string pt_path = GetMountDir() + "/exe_copy";

  // 1. Holding the backing file open for writing must cause `execve` via FUSE passthrough to fail
  // with `ETXTBSY`.
  {
    fbl::unique_fd backing_ro(open(backing_path.c_str(), O_RDONLY));
    ASSERT_TRUE(backing_ro.is_valid()) << strerror(errno);
    server->SetBackingFd(pt_file, backing_ro.get());
    auto clear_backing = fit::defer([&] { server->SetBackingFd(pt_file, -1); });

    fbl::unique_fd backing_rw(open(backing_path.c_str(), O_RDWR));
    ASSERT_TRUE(backing_rw.is_valid()) << strerror(errno);

    ASSERT_NO_FATAL_FAILURE(ExpectExecveFails(pt_path, ETXTBSY));
  }

  // 2. An active `MAP_SHARED | PROT_WRITE` mapping through FUSE passthrough must hold a write
  // mapping guard on the backing file even after both the FUSE fd and backing `O_RDWR` fd are
  // closed, causing `execve` on the backing file to fail with `ETXTBSY` until `munmap`.
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  test_helper::ScopedMMap mapped;
  {
    fbl::unique_fd backing_rw(open(backing_path.c_str(), O_RDWR));
    ASSERT_TRUE(backing_rw.is_valid()) << strerror(errno);
    server->SetBackingFd(pt_file, backing_rw.get());
    auto clear_backing = fit::defer([&] { server->SetBackingFd(pt_file, -1); });

    fbl::unique_fd pt_fd(open(pt_path.c_str(), O_RDWR));
    ASSERT_TRUE(pt_fd.is_valid()) << strerror(errno);
    mapped = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED, pt_fd.get(), 0));
  }

  ASSERT_NO_FATAL_FAILURE(ExpectExecveFails(backing_path, ETXTBSY));

  mapped.Unmap();

  // Once unmapped, executing the backing binary succeeds (stopped at post-execve `SIGTRAP`).
  {
    test_helper::ForkHelper helper;
    helper.OnlyWaitForForkedChildren();
    helper.KillChildrenOnDestroy();
    pid_t child = helper.RunInForkedProcess([&] {
      ASSERT_THAT(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr), SyscallSucceeds());
      char* const argv[] = {const_cast<char*>(backing_path.c_str()), nullptr};
      char* const envp[] = {nullptr};
      execve(backing_path.c_str(), argv, envp);
      FAIL() << "execve unexpectedly failed: " << strerror(errno);
    });
    ASSERT_GT(child, 0);

    int status = 0;
    ASSERT_THAT(HANDLE_EINTR(waitpid(child, &status, 0)), SyscallSucceedsWithValue(child));
    ASSERT_TRUE(WIFSTOPPED(status)) << "status=" << status;
    EXPECT_EQ(WSTOPSIG(status), SIGTRAP);
  }

  // 3. `execve(pt_path)` on a long-lived backing fd opened before its mount is remounted
  // `MS_NOEXEC` must detect the remount dynamically and fail with `EACCES`.
  {
    fbl::unique_fd backing_ro(open(backing_path.c_str(), O_RDONLY));
    ASSERT_TRUE(backing_ro.is_valid()) << strerror(errno);
    server->SetBackingFd(pt_file, backing_ro.get());
    auto clear_backing = fit::defer([&] { server->SetBackingFd(pt_file, -1); });

    ASSERT_THAT(mount(nullptr, exec_dir.path().c_str(), nullptr, MS_REMOUNT | MS_NOEXEC, nullptr),
                SyscallSucceeds());

    ASSERT_NO_FATAL_FAILURE(ExpectExecveFails(pt_path, EACCES));
  }
}

TEST_F(FuseServerTest, LookupUpdatesExistingNodeAttributes) {
  auto server = std::make_shared<CountingFuseServer>(0, 0);
  FileSystem& fs = server->fs();
  fs.RootDir()->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  fs.RootDir()->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  std::shared_ptr<File> file = fs.AddFileAtRoot("file1");
  fs.RootDir()->AddChild("file2", file);
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

  ASSERT_TRUE(Mount(server));

  std::string file1_path = GetMountDir() + "/file1";
  std::string file2_path = GetMountDir() + "/file2";

  fbl::unique_fd fd1(open(file1_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd1.is_valid()) << strerror(errno);

  struct stat st = {};
  ASSERT_EQ(fstat(fd1.get(), &st), 0) << strerror(errno);
  EXPECT_EQ(st.st_nlink, 1u);
  EXPECT_EQ(server->NonRootGetAttrCount(), 0u);

  // Simulate an external link count change returned when looking up a second
  // hard link to the already-cached node.
  file->IncrementNlink();
  fbl::unique_fd fd2(open(file2_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd2.is_valid()) << strerror(errno);

  ASSERT_EQ(fstat(fd1.get(), &st), 0) << strerror(errno);
  EXPECT_EQ(st.st_nlink, 2u);
  EXPECT_EQ(server->NonRootGetAttrCount(), 0u);
}

TEST_F(FuseServerTest, LinkUpdatesEntry) {
  class LinkTestServer : public CountingFuseServer {
   public:
    LinkTestServer() : CountingFuseServer(0, 0) {}

    uint64_t WaitForForget() {
      std::unique_lock guard(forget_mtx_);
      forget_cv_.wait(guard, [&]() { return forget_nlookup_.has_value(); });
      return *forget_nlookup_;
    }

   protected:
    testing::AssertionResult HandleForget(const struct fuse_in_header& in_header,
                                          const struct fuse_forget_in* forget_in) override {
      std::lock_guard guard(forget_mtx_);
      forget_nlookup_ = forget_in->nlookup;
      forget_cv_.notify_all();
      return testing::AssertionSuccess();
    }

   private:
    std::mutex forget_mtx_;
    std::condition_variable forget_cv_;
    std::optional<uint64_t> forget_nlookup_;
  };

  auto server = std::make_shared<LinkTestServer>();
  FileSystem& fs = server->fs();
  fs.RootDir()->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  fs.RootDir()->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  std::shared_ptr<File> file = fs.AddFileAtRoot("file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

  ASSERT_TRUE(Mount(server));

  std::string file_path = GetMountDir() + "/file";
  std::string link_path = GetMountDir() + "/link";

  fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  struct stat st = {};
  ASSERT_EQ(fstat(fd.get(), &st), 0) << strerror(errno);
  EXPECT_EQ(st.st_nlink, 1u);
  EXPECT_EQ(server->NonRootGetAttrCount(), 0u);

  ASSERT_EQ(link(file_path.c_str(), link_path.c_str()), 0) << strerror(errno);

  // Verify that the node attributes cached from FUSE_LINK's fuse_entry_out
  // reflect the updated link count without requiring a separate FUSE_GETATTR.
  ASSERT_EQ(fstat(fd.get(), &st), 0) << strerror(errno);
  EXPECT_EQ(st.st_nlink, 2u);
  if (test_helper::IsStarnix()) {
    EXPECT_EQ(server->NonRootGetAttrCount(), 0u);
  }

  fd.reset();
  ASSERT_EQ(unlink(file_path.c_str()), 0) << strerror(errno);
  ASSERT_EQ(unlink(link_path.c_str()), 0) << strerror(errno);

  // Both the initial lookup of "file" and the FUSE_LINK for "link" increment
  // the lookup count, so FUSE_FORGET should report nlookup == 2.
  EXPECT_EQ(server->WaitForForget(), 2u);
}

TEST_F(FuseServerTest, CreateWriteAndReadWithValidEntry) {
  class ReadWriteServer : public CountingFuseServer {
   public:
    ReadWriteServer() : CountingFuseServer(0, 0) {}

   protected:
    testing::AssertionResult HandleCreate(const std::shared_ptr<Node>& dir_node,
                                          const struct fuse_in_header& in_header,
                                          const struct fuse_create_in* create_in,
                                          const char* name) override {
      const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
      if (!dir) {
        return WriteDataFreeResponse(in_header, -ENOTDIR);
      }

      std::shared_ptr<File> node = fs().AddFileAt(dir, std::string(name));
      node->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
      node->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

      struct {
        fuse_entry_out entry_out;
        fuse_open_out open_out;
      } response = {};
      node->PopulateEntry(response.entry_out);
      response.open_out.fh = GetNextFileHandle();
      return WriteStructResponse(in_header, response);
    }

    testing::AssertionResult HandleWrite(std::shared_ptr<Node> node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_write_in* write_in,
                                         const void* buffer) override {
      std::lock_guard guard(data_mtx_);
      size_t end = static_cast<size_t>(write_in->offset) + write_in->size;
      if (content_.size() < end) {
        content_.resize(end);
      }
      memcpy(content_.data() + write_in->offset, buffer, write_in->size);
      node->SetSize(content_.size());

      fuse_write_out write_out = {
          .size = write_in->size,
      };
      return WriteStructResponse(in_header, write_out);
    }

    testing::AssertionResult HandleRead(std::shared_ptr<Node> node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_read_in* read_in) override {
      std::lock_guard guard(data_mtx_);
      if (read_in->offset >= content_.size()) {
        return WriteDataResponse(in_header, nullptr, 0);
      }
      size_t available = content_.size() - static_cast<size_t>(read_in->offset);
      size_t to_read = std::min<size_t>(read_in->size, available);
      return WriteDataResponse(in_header, content_.data() + read_in->offset, to_read);
    }

   private:
    std::mutex data_mtx_;
    std::string content_;
  };

  auto server = std::make_shared<ReadWriteServer>();
  server->fs().RootDir()->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  server->fs().RootDir()->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  ASSERT_TRUE(Mount(server));

  std::string file_path = GetMountDir() + "/hellosdcardtest";
  constexpr std::string_view kTestData = "Hello sdcard test\n";

  {
    fbl::unique_fd fd(open(file_path.c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0600));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    ASSERT_EQ(write(fd.get(), kTestData.data(), kTestData.size()),
              static_cast<ssize_t>(kTestData.size()))
        << strerror(errno);
  }

  uint64_t lookups_after_create = server->LookupCount();

  {
    fbl::unique_fd fd(open(file_path.c_str(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    char buf[64] = {};
    ssize_t bytes_read = read(fd.get(), buf, sizeof(buf));
    ASSERT_EQ(bytes_read, static_cast<ssize_t>(kTestData.size())) << strerror(errno);
    EXPECT_EQ(std::string_view(buf, static_cast<size_t>(bytes_read)), kTestData);
  }

  EXPECT_EQ(server->LookupCount(), lookups_after_create);
  if (test_helper::IsStarnix()) {
    EXPECT_EQ(server->NonRootGetAttrCount(), 1u);
  }
}

TEST_F(FuseServerTest, ConcurrentLazyUnmountDuringLookupAndEscape) {
  test_helper::ScopedTempDir temp_dir;
  std::string mount_dir = temp_dir.path() + "/mnt";
  ASSERT_EQ(mkdir(mount_dir.c_str(), 0700), 0) << strerror(errno);

  {
    fbl::unique_fd probe_fd(open("/dev/fuse", O_RDWR | O_CLOEXEC));
    if (!probe_fd.is_valid() && (errno == ENOENT || errno == ENODEV)) {
      GTEST_SKIP() << "/dev/fuse is not available";
    }
    ASSERT_TRUE(probe_fd.is_valid()) << strerror(errno);
  }

  struct stat stat_buffer = {};
  ASSERT_EQ(stat(mount_dir.c_str(), &stat_buffer), 0) << strerror(errno);
  const mode_t root_mode = stat_buffer.st_mode & S_IFMT;

  std::atomic<bool> stop{false};
  std::string probe_child = mount_dir + "/probe";
  std::string probe_parent = mount_dir + "/..";

  std::thread enter_thread([&]() {
    struct stat st = {};
    while (!stop.load(std::memory_order_relaxed)) {
      stat(probe_child.c_str(), &st);
    }
  });
  std::thread escape_thread([&]() {
    struct stat st = {};
    while (!stop.load(std::memory_order_relaxed)) {
      stat(probe_parent.c_str(), &st);
    }
  });
  auto cleanup_threads = fit::defer([&]() {
    stop.store(true, std::memory_order_relaxed);
    if (enter_thread.joinable()) {
      enter_thread.join();
    }
    if (escape_thread.joinable()) {
      escape_thread.join();
    }
  });

  for (int i = 0; i < 32; ++i) {
    fbl::unique_fd fuse_fd1(open("/dev/fuse", O_RDWR | O_CLOEXEC));
    ASSERT_TRUE(fuse_fd1.is_valid()) << strerror(errno);
    std::string options1 = fxl::StringPrintf("fd=%i,rootmode=%o,user_id=%u,group_id=%u",
                                             fuse_fd1.get(), root_mode, getuid(), getgid());
    ASSERT_EQ(mount("fuse", mount_dir.c_str(), "fuse", 0, options1.c_str()), 0) << strerror(errno);
    fuse_fd1.reset();

    fbl::unique_fd fuse_fd2(open("/dev/fuse", O_RDWR | O_CLOEXEC));
    ASSERT_TRUE(fuse_fd2.is_valid()) << strerror(errno);
    std::string options2 = fxl::StringPrintf("fd=%i,rootmode=%o,user_id=%u,group_id=%u",
                                             fuse_fd2.get(), root_mode, getuid(), getgid());
    ASSERT_EQ(mount("fuse", mount_dir.c_str(), "fuse", 0, options2.c_str()), 0) << strerror(errno);
    fuse_fd2.reset();

    // Detach both stacked mounts while lookup threads traverse enter_mount/escape_mount.
    ASSERT_EQ(umount2(mount_dir.c_str(), MNT_DETACH), 0) << strerror(errno);
    ASSERT_EQ(umount2(mount_dir.c_str(), MNT_DETACH), 0) << strerror(errno);
  }
}

TEST_F(FuseServerTest, EpollDevFuse) {
  test_helper::ScopedTempDir temp_dir;
  std::string mount_dir = temp_dir.path() + "/mnt";
  ASSERT_EQ(mkdir(mount_dir.c_str(), 0700), 0) << strerror(errno);

  fbl::unique_fd fuse_fd(open("/dev/fuse", O_RDWR | O_CLOEXEC));
  if (!fuse_fd.is_valid() && (errno == ENOENT || errno == ENODEV)) {
    GTEST_SKIP() << "/dev/fuse is not available";
  }
  ASSERT_TRUE(fuse_fd.is_valid()) << strerror(errno);

  fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
  ASSERT_TRUE(epfd.is_valid()) << strerror(errno);

  struct stat stat_buffer = {};
  ASSERT_EQ(stat(mount_dir.c_str(), &stat_buffer), 0) << strerror(errno);
  std::string options = fxl::StringPrintf("fd=%i,rootmode=%o,user_id=%u,group_id=%u", fuse_fd.get(),
                                          stat_buffer.st_mode & S_IFMT, getuid(), getgid());
  ASSERT_EQ(mount("fuse", mount_dir.c_str(), "fuse", 0, options.c_str()), 0) << strerror(errno);
  auto cleanup = fit::defer([&]() { umount2(mount_dir.c_str(), MNT_DETACH); });

  struct epoll_event ev = {
      .events = EPOLLIN,
      .data = {.fd = fuse_fd.get()},
  };
  ASSERT_EQ(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, fuse_fd.get(), &ev), 0) << strerror(errno);

  // Trigger a lookup on a background thread in case the kernel defers queueing FUSE_INIT until
  // the first filesystem access.
  std::thread trigger_thread([&]() {
    struct stat st = {};
    stat((mount_dir + "/probe").c_str(), &st);
  });
  auto join_trigger = fit::defer([&]() {
    fuse_fd.reset();
    if (trigger_thread.joinable()) {
      trigger_thread.join();
    }
  });

  struct epoll_event out_ev = {};
  ASSERT_EQ(HANDLE_EINTR(epoll_wait(epfd.get(), &out_ev, 1, 5000)), 1) << strerror(errno);
  EXPECT_NE(out_ev.events & EPOLLIN, 0u);
  EXPECT_EQ(out_ev.data.fd, fuse_fd.get());

  std::vector<uint8_t> req_buf(FUSE_MIN_READ_BUFFER * 2);
  ssize_t read_len = read(fuse_fd.get(), req_buf.data(), req_buf.size());
  ASSERT_GE(read_len, static_cast<ssize_t>(sizeof(fuse_in_header) + sizeof(fuse_init_in)))
      << strerror(errno);

  fuse_in_header in_header = {};
  memcpy(&in_header, req_buf.data(), sizeof(in_header));
  ASSERT_EQ(in_header.opcode, static_cast<uint32_t>(FUSE_INIT));

  struct {
    fuse_out_header header;
    fuse_init_out init_out;
  } init_reply = {
      .header = {
          .len = sizeof(init_reply),
          .error = 0,
          .unique = in_header.unique,
      },
      .init_out = {
          .major = FUSE_KERNEL_VERSION,
          .minor = FUSE_KERNEL_MINOR_VERSION,
      },
  };
  ASSERT_EQ(write(fuse_fd.get(), &init_reply, sizeof(init_reply)),
            static_cast<ssize_t>(sizeof(init_reply)))
      << strerror(errno);

  // Wait for the subsequent request from the probe thread via epoll_wait and reject it with ENOENT.
  out_ev = {};
  ASSERT_EQ(HANDLE_EINTR(epoll_wait(epfd.get(), &out_ev, 1, 5000)), 1) << strerror(errno);
  EXPECT_NE(out_ev.events & EPOLLIN, 0u);

  read_len = read(fuse_fd.get(), req_buf.data(), req_buf.size());
  ASSERT_GE(read_len, static_cast<ssize_t>(sizeof(fuse_in_header))) << strerror(errno);
  memcpy(&in_header, req_buf.data(), sizeof(in_header));

  fuse_out_header err_reply = {
      .len = sizeof(fuse_out_header),
      .error = -ENOENT,
      .unique = in_header.unique,
  };
  ASSERT_EQ(write(fuse_fd.get(), &err_reply, sizeof(err_reply)),
            static_cast<ssize_t>(sizeof(err_reply)))
      << strerror(errno);

  trigger_thread.join();

  ev.events = EPOLLIN | EPOLLOUT;
  ASSERT_EQ(epoll_ctl(epfd.get(), EPOLL_CTL_MOD, fuse_fd.get(), &ev), 0) << strerror(errno);
  ASSERT_EQ(epoll_ctl(epfd.get(), EPOLL_CTL_DEL, fuse_fd.get(), nullptr), 0) << strerror(errno);
}

TEST_F(FuseServerTest, FallocateEnosysTranslatesAndShortCircuitsToEopnotsupp) {
  class EnosysFallocateServer : public CountingFuseServer {
   public:
    EnosysFallocateServer() : CountingFuseServer(0, 0) {}

    uint64_t FallocateCount() const { return fallocate_count_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleFallocate(
        const std::shared_ptr<Node>& node, const struct fuse_in_header& in_header,
        const struct fuse_fallocate_in* fallocate_in) override {
      fallocate_count_.fetch_add(1, std::memory_order_relaxed);
      return WriteDataFreeResponse(in_header, -ENOSYS);
    }

   private:
    std::atomic_uint64_t fallocate_count_ = 0;
  };

  auto server = std::make_shared<EnosysFallocateServer>();
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("file");
  file->SetPermissions(0666);
  ASSERT_TRUE(Mount(server));

  std::string file_path = GetMountDir() + "/file";
  fbl::unique_fd fd(open(file_path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  EXPECT_EQ(fallocate(fd.get(), 0, 0, 4096), -1);
  EXPECT_EQ(errno, EOPNOTSUPP);
  EXPECT_EQ(server->FallocateCount(), 1u);

  // Subsequent calls must short-circuit in the kernel without another FUSE_FALLOCATE round-trip.
  EXPECT_EQ(fallocate(fd.get(), 0, 0, 4096), -1);
  EXPECT_EQ(errno, EOPNOTSUPP);
  EXPECT_EQ(server->FallocateCount(), 1u);
}

TEST_F(FuseServerTest, FallocateExtendsSizeAndRespectsKeepSize) {
  static constexpr uint64_t kExpectedFh = 0x4242;

  class FallocateServer : public CountingFuseServer {
   public:
    FallocateServer() : CountingFuseServer(0, 0) {}

    uint64_t FallocateCount() const { return fallocate_count_.load(std::memory_order_relaxed); }
    uint64_t LastFh() const { return last_fh_.load(std::memory_order_relaxed); }
    uint32_t LastMode() const { return last_mode_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleOpen(const std::shared_ptr<Node>& node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_open_in* open_in) override {
      struct fuse_open_out open_out = {};
      open_out.fh = kExpectedFh;
      return WriteStructResponse(in_header, open_out);
    }

    testing::AssertionResult HandleFallocate(
        const std::shared_ptr<Node>& node, const struct fuse_in_header& in_header,
        const struct fuse_fallocate_in* fallocate_in) override {
      fallocate_count_.fetch_add(1, std::memory_order_relaxed);
      last_fh_.store(fallocate_in->fh, std::memory_order_relaxed);
      last_mode_.store(fallocate_in->mode, std::memory_order_relaxed);
      if ((fallocate_in->mode & FALLOC_FL_KEEP_SIZE) == 0) {
        uint64_t end = fallocate_in->offset + fallocate_in->length;
        fuse_attr_out attr_out = {};
        node->PopulateAttr(attr_out);
        if (end > attr_out.attr.size) {
          node->SetSize(end);
        }
      }
      return WriteAckResponse(in_header);
    }

   private:
    std::atomic_uint64_t fallocate_count_ = 0;
    std::atomic_uint64_t last_fh_ = 0;
    std::atomic_uint32_t last_mode_ = 0;
  };

  auto server = std::make_shared<FallocateServer>();
  server->fs().RootDir()->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  server->fs().RootDir()->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("file");
  file->SetPermissions(0666);
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  ASSERT_TRUE(Mount(server));

  std::string file_path = GetMountDir() + "/file";
  fbl::unique_fd fd(open(file_path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  struct stat st = {};
  ASSERT_EQ(fstat(fd.get(), &st), 0) << strerror(errno);
  EXPECT_EQ(st.st_size, 0);

  // Invalid zero length must fail before reaching the FUSE server.
  EXPECT_EQ(fallocate(fd.get(), 0, 0, 0), -1);
  EXPECT_EQ(errno, EINVAL);
  EXPECT_EQ(server->FallocateCount(), 0u);

  // Default mode (0) extends file size and invalidates cached attributes.
  ASSERT_EQ(fallocate(fd.get(), 0, 0, 8192), 0) << strerror(errno);
  EXPECT_EQ(server->FallocateCount(), 1u);
  EXPECT_EQ(server->LastFh(), kExpectedFh);
  ASSERT_EQ(fstat(fd.get(), &st), 0) << strerror(errno);
  EXPECT_EQ(st.st_size, 8192);

  // FALLOC_FL_KEEP_SIZE preserves st_size, but still invalidates cached attributes such as
  // st_blocks.
  const uint64_t getattr_count = server->NonRootGetAttrCount();
  ASSERT_EQ(fallocate(fd.get(), FALLOC_FL_KEEP_SIZE, 8192, 4096), 0) << strerror(errno);
  EXPECT_EQ(server->FallocateCount(), 2u);
  EXPECT_EQ(server->LastFh(), kExpectedFh);
  ASSERT_EQ(fstat(fd.get(), &st), 0) << strerror(errno);
  EXPECT_EQ(st.st_size, 8192);
  EXPECT_GT(server->NonRootGetAttrCount(), getattr_count);

  // Punching a hole and zeroing a range are sent to the FUSE server with their mode bits.
  ASSERT_EQ(fallocate(fd.get(), FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 4096), 0)
      << strerror(errno);
  EXPECT_EQ(server->FallocateCount(), 3u);
  EXPECT_EQ(server->LastMode(), static_cast<uint32_t>(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE));
  ASSERT_EQ(fstat(fd.get(), &st), 0) << strerror(errno);
  EXPECT_EQ(st.st_size, 8192);

  ASSERT_EQ(fallocate(fd.get(), FALLOC_FL_ZERO_RANGE, 8192, 4096), 0) << strerror(errno);
  EXPECT_EQ(server->FallocateCount(), 4u);
  EXPECT_EQ(server->LastMode(), static_cast<uint32_t>(FALLOC_FL_ZERO_RANGE));
  ASSERT_EQ(fstat(fd.get(), &st), 0) << strerror(errno);
  EXPECT_EQ(st.st_size, 12288);

  // Modes that FUSE does not support fail without reaching the FUSE server.
  EXPECT_EQ(fallocate(fd.get(), FALLOC_FL_COLLAPSE_RANGE, 0, 4096), -1);
  EXPECT_EQ(errno, EOPNOTSUPP);
  EXPECT_EQ(server->FallocateCount(), 4u);
}

TEST_F(FuseServerTest, FallocateAndFtruncateRlimitFsize) {
  class RlimitServer : public FuseServer {
   public:
    uint64_t FallocateCount() const { return fallocate_count_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleFallocate(
        const std::shared_ptr<Node>& node, const struct fuse_in_header& in_header,
        const struct fuse_fallocate_in* fallocate_in) override {
      fallocate_count_.fetch_add(1, std::memory_order_relaxed);
      if ((fallocate_in->mode & FALLOC_FL_KEEP_SIZE) == 0) {
        uint64_t end = fallocate_in->offset + fallocate_in->length;
        fuse_attr_out attr_out = {};
        node->PopulateAttr(attr_out);
        if (end > attr_out.attr.size) {
          node->SetSize(end);
        }
      }
      return WriteAckResponse(in_header);
    }

   private:
    std::atomic_uint64_t fallocate_count_ = 0;
  };

  static std::atomic_size_t sigxfsz_count = 0;
  sigxfsz_count.store(0, std::memory_order_relaxed);

  struct sigaction sa = {};
  sa.sa_handler = +[](int) { sigxfsz_count.fetch_add(1, std::memory_order_relaxed); };
  sigemptyset(&sa.sa_mask);
  struct sigaction old_sa = {};
  ASSERT_EQ(sigaction(SIGXFSZ, &sa, &old_sa), 0) << strerror(errno);
  auto restore_sig = fit::defer([&] { sigaction(SIGXFSZ, &old_sa, nullptr); });

  struct rlimit old_limit = {};
  ASSERT_EQ(getrlimit(RLIMIT_FSIZE, &old_limit), 0) << strerror(errno);
  auto with_fsize_limit = [&](rlim_t soft_limit, auto fn) {
    struct rlimit limit = {.rlim_cur = soft_limit, .rlim_max = old_limit.rlim_max};
    EXPECT_EQ(setrlimit(RLIMIT_FSIZE, &limit), 0);
    auto restore = fit::defer([&] {
      int saved_errno = errno;
      EXPECT_EQ(setrlimit(RLIMIT_FSIZE, &old_limit), 0);
      errno = saved_errno;
    });
    return fn();
  };

  auto server = std::make_shared<RlimitServer>();
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("file");
  file->SetSize(4096);
  file->SetPermissions(0666);
  ASSERT_TRUE(Mount(server));

  std::string file_path = GetMountDir() + "/file";
  fbl::unique_fd fd(open(file_path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  // Ranges within the current size, FALLOC_FL_KEEP_SIZE, and unsupported modes do not raise
  // SIGXFSZ.
  EXPECT_EQ(with_fsize_limit(1024, [&] { return fallocate(fd.get(), 0, 0, 2048); }), 0)
      << strerror(errno);
  EXPECT_EQ(
      with_fsize_limit(1024, [&] { return fallocate(fd.get(), FALLOC_FL_KEEP_SIZE, 4096, 4096); }),
      0)
      << strerror(errno);
  EXPECT_EQ(with_fsize_limit(1024,
                             [&] {
                               return fallocate(fd.get(),
                                                FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE, 4096,
                                                4096);
                             }),
            0)
      << strerror(errno);
  EXPECT_EQ(with_fsize_limit(
                1024, [&] { return fallocate(fd.get(), FALLOC_FL_COLLAPSE_RANGE, 4096, 4096); }),
            -1);
  EXPECT_EQ(errno, EOPNOTSUPP);
  EXPECT_EQ(sigxfsz_count.load(std::memory_order_relaxed), 0u);
  EXPECT_EQ(server->FallocateCount(), 3u);

  // Growing past RLIMIT_FSIZE fails with EFBIG, raises SIGXFSZ, and does not reach the daemon.
  EXPECT_EQ(with_fsize_limit(1024, [&] { return fallocate(fd.get(), 0, 4096, 4096); }), -1);
  EXPECT_EQ(errno, EFBIG);
  EXPECT_EQ(sigxfsz_count.load(std::memory_order_relaxed), 1u);
  EXPECT_EQ(
      with_fsize_limit(1024, [&] { return fallocate(fd.get(), FALLOC_FL_ZERO_RANGE, 4096, 4096); }),
      -1);
  EXPECT_EQ(errno, EFBIG);
  EXPECT_EQ(sigxfsz_count.load(std::memory_order_relaxed), 2u);
  EXPECT_EQ(server->FallocateCount(), 3u);

  // Shrinking above RLIMIT_FSIZE succeeds, while growing past RLIMIT_FSIZE fails with EFBIG.
  EXPECT_EQ(with_fsize_limit(1024, [&] { return ftruncate(fd.get(), 2048); }), 0)
      << strerror(errno);
  EXPECT_EQ(sigxfsz_count.load(std::memory_order_relaxed), 2u);
  EXPECT_EQ(with_fsize_limit(1024, [&] { return ftruncate(fd.get(), 3072); }), -1);
  EXPECT_EQ(errno, EFBIG);
  EXPECT_EQ(sigxfsz_count.load(std::memory_order_relaxed), 3u);
}

namespace {

class PrivilegeFallocateServer : public FuseServer {
 public:
  explicit PrivilegeFallocateServer(bool enosys_fallocate = false)
      : enosys_fallocate_(enosys_fallocate) {}

  uint64_t FallocateCount() const { return fallocate_count_.load(std::memory_order_relaxed); }
  void SetFailRemoveXAttr(bool fail) { fail_remove_xattr_.store(fail, std::memory_order_relaxed); }

 protected:
  testing::AssertionResult HandleSetAttr(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_setattr_in* setattr_in) override {
    if ((setattr_in->valid & FATTR_MODE) != 0) {
      node->SetPermissions(setattr_in->mode & ~static_cast<uint32_t>(S_IFMT));
    }
    if ((setattr_in->valid & FATTR_SIZE) != 0) {
      node->SetSize(setattr_in->size);
    }
    fuse_attr_out attr_out = {};
    node->PopulateAttr(attr_out);
    return WriteStructResponse(in_header, attr_out);
  }

  testing::AssertionResult HandleGetXAttr(const std::shared_ptr<Node>& node,
                                          const struct fuse_in_header& in_header,
                                          const struct fuse_getxattr_in* getxattr_in,
                                          const char* name) override {
    std::vector<uint8_t> value;
    {
      std::scoped_lock guard(xattr_mtx_);
      auto node_it = xattrs_.find(in_header.nodeid);
      if (node_it == xattrs_.end()) {
        return WriteDataFreeResponse(in_header, -ENODATA);
      }
      auto attr_it = node_it->second.find(name);
      if (attr_it == node_it->second.end()) {
        return WriteDataFreeResponse(in_header, -ENODATA);
      }
      value = attr_it->second;
    }
    if (getxattr_in->size == 0) {
      struct fuse_getxattr_out getxattr_out = {.size = static_cast<uint32_t>(value.size())};
      return WriteStructResponse(in_header, getxattr_out);
    }
    if (getxattr_in->size < value.size()) {
      return WriteDataFreeResponse(in_header, -ERANGE);
    }
    return WriteDataResponse(in_header, value.data(), value.size());
  }

  testing::AssertionResult HandleSetXAttr(const std::shared_ptr<Node>& node,
                                          const struct fuse_in_header& in_header,
                                          const struct fuse_setxattr_in* setxattr_in,
                                          const char* name, const void* value) override {
    std::scoped_lock guard(xattr_mtx_);
    const auto* bytes = static_cast<const uint8_t*>(value);
    xattrs_[in_header.nodeid][name].assign(bytes, bytes + setxattr_in->size);
    return WriteAckResponse(in_header);
  }

  testing::AssertionResult HandleRemoveXAttr(const std::shared_ptr<Node>& node,
                                             const struct fuse_in_header& in_header,
                                             const char* name) override {
    if (strcmp(name, "security.capability") == 0 &&
        fail_remove_xattr_.load(std::memory_order_relaxed)) {
      return WriteDataFreeResponse(in_header, -EIO);
    }
    std::scoped_lock guard(xattr_mtx_);
    auto node_it = xattrs_.find(in_header.nodeid);
    if (node_it == xattrs_.end() || node_it->second.erase(name) == 0) {
      return WriteDataFreeResponse(in_header, -ENODATA);
    }
    return WriteAckResponse(in_header);
  }

  testing::AssertionResult HandleFallocate(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_fallocate_in* fallocate_in) override {
    fallocate_count_.fetch_add(1, std::memory_order_relaxed);
    if (enosys_fallocate_) {
      return WriteDataFreeResponse(in_header, -ENOSYS);
    }
    fuse_attr_out attr_out = {};
    node->PopulateAttr(attr_out);
    EXPECT_EQ(attr_out.attr.mode & static_cast<uint32_t>(S_ISUID | S_ISGID), 0u);
    {
      std::scoped_lock guard(xattr_mtx_);
      auto node_it = xattrs_.find(in_header.nodeid);
      EXPECT_TRUE(node_it == xattrs_.end() ||
                  node_it->second.find("security.capability") == node_it->second.end());
    }
    if ((fallocate_in->mode & FALLOC_FL_KEEP_SIZE) == 0) {
      uint64_t end = fallocate_in->offset + fallocate_in->length;
      if (end > attr_out.attr.size) {
        node->SetSize(end);
      }
    }
    return WriteAckResponse(in_header);
  }

 private:
  bool enosys_fallocate_;
  std::atomic_bool fail_remove_xattr_ = false;
  std::mutex xattr_mtx_;
  std::unordered_map<uint64_t, std::unordered_map<std::string, std::vector<uint8_t>>> xattrs_
      __TA_GUARDED(xattr_mtx_);
  std::atomic_uint64_t fallocate_count_ = 0;
};

}  // namespace

TEST_F(FuseServerTest, FallocatePrivilegeClearingAndValidationOrder) {
  if ((!test_helper::HasCapabilityEffective(CAP_SETFCAP) ||
       !test_helper::HasCapabilityEffective(CAP_FSETID)) &&
      !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Caller lacks CAP_SETFCAP or CAP_FSETID, skipping test.";
  }

  static volatile sig_atomic_t sigxfsz_count = 0;
  sigxfsz_count = 0;

  test_helper::ScopedSigAction scoped_sigxfsz(
      SIGXFSZ, +[](int) { sigxfsz_count = sigxfsz_count + 1; });

  auto server = std::make_shared<PrivilegeFallocateServer>();
  server->fs().RootDir()->SetEntryValidDuration(60);
  server->fs().RootDir()->SetAttrValidDuration(0);
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("priv_file");
  file->SetPermissions(S_ISUID | S_ISGID | 0777);
  file->SetEntryValidDuration(60);
  file->SetAttrValidDuration(0);

  ASSERT_TRUE(Mount(server));

  std::string file_path = GetMountDir() + "/priv_file";
  fbl::unique_fd fd(open(file_path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  auto grant_privileges = [&] {
    ASSERT_THAT(chmod(file_path.c_str(), S_ISUID | S_ISGID | 0777), SyscallSucceeds());
    ASSERT_THAT(test_helper::SetFileCapabilitiesV2(file_path, 1ULL << CAP_NET_RAW),
                SyscallSucceeds());
  };
  auto expect_privileges_intact = [&] {
    struct stat st = {};
    ASSERT_THAT(stat(file_path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID),
              static_cast<mode_t>(S_ISUID | S_ISGID));
    EXPECT_THAT(getxattr(file_path.c_str(), "security.capability", nullptr, 0), SyscallSucceeds());
  };
  auto expect_privileges_cleared = [&] {
    struct stat st = {};
    ASSERT_THAT(stat(file_path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID), 0u);
    EXPECT_THAT(getxattr(file_path.c_str(), "security.capability", nullptr, 0),
                SyscallFailsWithErrno(ENODATA));
  };

  grant_privileges();
  expect_privileges_intact();

  // Unsupported modes and `RLIMIT_FSIZE` rejections must fail without clearing privileges.
  {
    test_helper::UnsetCapabilityEffective(CAP_FSETID);
    auto restore_fsetid = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FSETID); });

    EXPECT_THAT(fallocate(fd.get(), FALLOC_FL_COLLAPSE_RANGE, 0, 16),
                SyscallFailsWithErrno(EOPNOTSUPP));

    struct rlimit old_limit = {};
    ASSERT_THAT(getrlimit(RLIMIT_FSIZE, &old_limit), SyscallSucceeds());
    struct rlimit low_limit = {.rlim_cur = 8, .rlim_max = old_limit.rlim_max};
    ASSERT_THAT(setrlimit(RLIMIT_FSIZE, &low_limit), SyscallSucceeds());
    auto restore_limit =
        fit::defer([&] { EXPECT_THAT(setrlimit(RLIMIT_FSIZE, &old_limit), SyscallSucceeds()); });
    EXPECT_THAT(fallocate(fd.get(), 0, 0, 16), SyscallFailsWithErrno(EFBIG));
    EXPECT_EQ(sigxfsz_count, 1);
  }
  EXPECT_EQ(server->FallocateCount(), 0u);
  expect_privileges_intact();

  // Valid `Allocate`, `Zero`, and `PunchHole` calls must clear both `S_ISUID`/`S_ISGID` and
  // `security.capability`.
  const std::vector<int> kValidModes = {
      0,
      FALLOC_FL_ZERO_RANGE,
      FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
  };
  for (size_t i = 0; i < kValidModes.size(); ++i) {
    SCOPED_TRACE(kValidModes[i]);
    grant_privileges();
    expect_privileges_intact();

    {
      test_helper::UnsetCapabilityEffective(CAP_FSETID);
      auto restore_fsetid = fit::defer([] { test_helper::SetCapabilityEffective(CAP_FSETID); });
      ASSERT_THAT(fallocate(fd.get(), kValidModes[i], 0, 16), SyscallSucceeds());
    }
    EXPECT_EQ(server->FallocateCount(), i + 1);
    expect_privileges_cleared();
  }

  // Failing `FUSE_REMOVEXATTR` with `-EIO` must fail `fallocate` before sending `FUSE_FALLOCATE`.
  grant_privileges();
  expect_privileges_intact();
  server->SetFailRemoveXAttr(true);
  EXPECT_THAT(fallocate(fd.get(), 0, 0, 16), SyscallFailsWithErrno(EIO));
  server->SetFailRemoveXAttr(false);
  EXPECT_EQ(server->FallocateCount(), kValidModes.size());
  expect_privileges_intact();
}

TEST_F(FuseServerTest, FallocateCachedEnosysPreservesPrivileges) {
  if (!test_helper::HasCapabilityEffective(CAP_SETFCAP) && !test_helper::IsStarnix()) {
    GTEST_SKIP() << "Caller lacks CAP_SETFCAP, skipping test.";
  }

  auto server = std::make_shared<PrivilegeFallocateServer>(/* enosys_fallocate= */ true);
  server->fs().RootDir()->SetEntryValidDuration(60);
  server->fs().RootDir()->SetAttrValidDuration(0);
  std::shared_ptr<File> probe = server->fs().AddFileAtRoot("probe");
  probe->SetPermissions(0666);
  std::shared_ptr<File> priv_file = server->fs().AddFileAtRoot("priv_file");
  priv_file->SetPermissions(S_ISUID | S_ISGID | 0777);
  priv_file->SetEntryValidDuration(60);
  priv_file->SetAttrValidDuration(0);

  ASSERT_TRUE(Mount(server));

  std::string probe_path = GetMountDir() + "/probe";
  fbl::unique_fd probe_fd(open(probe_path.c_str(), O_RDWR));
  ASSERT_TRUE(probe_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(fallocate(probe_fd.get(), 0, 0, 16), SyscallFailsWithErrno(EOPNOTSUPP));
  EXPECT_EQ(server->FallocateCount(), 1u);
  probe_fd.reset();

  std::string priv_path = GetMountDir() + "/priv_file";
  ASSERT_THAT(test_helper::SetFileCapabilitiesV2(priv_path, 1ULL << CAP_NET_RAW),
              SyscallSucceeds());

  {
    fbl::unique_fd priv_fd(open(priv_path.c_str(), O_RDWR));
    ASSERT_TRUE(priv_fd.is_valid()) << strerror(errno);
    const bool had_fsetid = test_helper::HasCapabilityEffective(CAP_FSETID);
    if (had_fsetid) {
      test_helper::UnsetCapabilityEffective(CAP_FSETID);
    }
    auto restore_fsetid = fit::defer([had_fsetid] {
      if (had_fsetid) {
        test_helper::SetCapabilityEffective(CAP_FSETID);
      }
    });
    EXPECT_THAT(fallocate(priv_fd.get(), 0, 0, 16), SyscallFailsWithErrno(EOPNOTSUPP));
  }
  EXPECT_EQ(server->FallocateCount(), 1u);

  struct stat st = {};
  ASSERT_THAT(stat(priv_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & static_cast<mode_t>(S_ISUID | S_ISGID),
            static_cast<mode_t>(S_ISUID | S_ISGID));
  EXPECT_THAT(getxattr(priv_path.c_str(), "security.capability", nullptr, 0), SyscallSucceeds());
}

TEST_F(FuseServerTest, TruncateNonRegularFileFailsWithoutSetAttr) {
  class Fifo : public Node {
   public:
    explicit Fifo(uint64_t id) : Node(S_IFIFO, id) {}
  };

  class SetAttrCountingServer : public FuseServer {
   public:
    uint64_t SetAttrCount() const { return setattr_count_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleSetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_setattr_in* setattr_in) override {
      setattr_count_.fetch_add(1, std::memory_order_relaxed);
      return FuseServer::HandleSetAttr(node, in_header, setattr_in);
    }

   private:
    std::atomic_uint64_t setattr_count_ = 0;
  };

  auto server = std::make_shared<SetAttrCountingServer>();
  std::shared_ptr<Fifo> fifo =
      server->fs().AddNodeAt<Fifo>(server->fs().RootDir(), "fifo",
                                   [](uint64_t nodeid) { return std::make_shared<Fifo>(nodeid); });
  // Include setuid/setgid bits to verify VFS rejects non-regular files before stripping privileges
  // or checking RLIMIT_FSIZE.
  fifo->SetPermissions(S_ISUID | S_ISGID | 0666);
  ASSERT_TRUE(Mount(server));

  struct rlimit old_limit = {};
  ASSERT_EQ(getrlimit(RLIMIT_FSIZE, &old_limit), 0) << strerror(errno);
  struct rlimit low_limit = {.rlim_cur = 1024, .rlim_max = old_limit.rlim_max};
  ASSERT_EQ(setrlimit(RLIMIT_FSIZE, &low_limit), 0) << strerror(errno);
  auto restore_limit = fit::defer([&] { EXPECT_EQ(setrlimit(RLIMIT_FSIZE, &old_limit), 0); });

  std::string fifo_path = GetMountDir() + "/fifo";
  EXPECT_EQ(truncate(fifo_path.c_str(), 4096), -1);
  EXPECT_EQ(errno, EINVAL);

  fbl::unique_fd fd(open(fifo_path.c_str(), O_RDWR | O_NONBLOCK));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  EXPECT_EQ(ftruncate(fd.get(), 4096), -1);
  EXPECT_EQ(errno, EINVAL);

  EXPECT_EQ(server->SetAttrCount(), 0u);
}

TEST_F(FuseServerTest, UtimensatRepeatedTimestampsDeliverSetAttr) {
  class SetAttrCountingServer : public FuseServer {
   public:
    uint64_t SetAttrCount() const { return setattr_count_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleSetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_setattr_in* setattr_in) override {
      setattr_count_.fetch_add(1, std::memory_order_relaxed);
      return FuseServer::HandleSetAttr(node, in_header, setattr_in);
    }

   private:
    std::atomic_uint64_t setattr_count_ = 0;
  };

  auto server = std::make_shared<SetAttrCountingServer>();
  server->fs().AddFileAtRoot("file");
  ASSERT_TRUE(Mount(server));

  std::string file_path = GetMountDir() + "/file";
  const struct timespec explicit_both[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 3000, .tv_nsec = 0},
  };
  const struct timespec explicit_atime[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 0, .tv_nsec = UTIME_OMIT},
  };
  const struct timespec omit_both[2] = {
      {.tv_sec = 0, .tv_nsec = UTIME_OMIT},
      {.tv_sec = 0, .tv_nsec = UTIME_OMIT},
  };

  ASSERT_THAT(utimensat(AT_FDCWD, file_path.c_str(), explicit_both, 0), SyscallSucceeds());
  EXPECT_EQ(server->SetAttrCount(), 1u);

  // Repeating identical timestamps must still deliver FUSE_SETATTR.
  ASSERT_THAT(utimensat(AT_FDCWD, file_path.c_str(), explicit_both, 0), SyscallSucceeds());
  EXPECT_EQ(server->SetAttrCount(), 2u);

  ASSERT_THAT(utimensat(AT_FDCWD, file_path.c_str(), explicit_atime, 0), SyscallSucceeds());
  EXPECT_EQ(server->SetAttrCount(), 3u);

  // [UTIME_OMIT, UTIME_OMIT] must not deliver FUSE_SETATTR.
  ASSERT_THAT(utimensat(AT_FDCWD, file_path.c_str(), omit_both, 0), SyscallSucceeds());
  EXPECT_EQ(server->SetAttrCount(), 3u);
}

TEST_F(FuseServerTest, PassthroughFallocate) {
  class PassthroughFallocateServer : public PassthroughMmapServer {
   public:
    void SetBackingFd(std::shared_ptr<Node> node, int fd) {
      std::lock_guard guard(backing_mu_);
      backing_fds_[node] = fd;
    }

    uint64_t FallocateCount() const { return fallocate_count_.load(std::memory_order_relaxed); }

    testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_getattr_in* getattr_in) override {
      {
        std::lock_guard guard(backing_mu_);
        auto it = backing_fds_.find(node);
        if (it != backing_fds_.end()) {
          struct stat st = {};
          if (fstat(it->second, &st) == 0) {
            node->SetSize(static_cast<uint64_t>(st.st_size));
          }
        }
      }
      return PassthroughMmapServer::HandleGetAttr(node, in_header, getattr_in);
    }

    testing::AssertionResult HandleFallocate(
        const std::shared_ptr<Node>& node, const struct fuse_in_header& in_header,
        const struct fuse_fallocate_in* fallocate_in) override {
      fallocate_count_.fetch_add(1, std::memory_order_relaxed);
      int backing_fd = -1;
      {
        std::lock_guard guard(backing_mu_);
        auto it = backing_fds_.find(node);
        if (it != backing_fds_.end()) {
          backing_fd = it->second;
        }
      }
      if (backing_fd >= 0) {
        if (fallocate(backing_fd, static_cast<int>(fallocate_in->mode),
                      static_cast<off_t>(fallocate_in->offset),
                      static_cast<off_t>(fallocate_in->length)) != 0) {
          return WriteDataFreeResponse(in_header, -errno);
        }
        return WriteAckResponse(in_header);
      }
      return WriteDataFreeResponse(in_header, -ENOSYS);
    }

   private:
    std::mutex backing_mu_;
    std::unordered_map<std::shared_ptr<Node>, int> backing_fds_ __TA_GUARDED(backing_mu_);
    std::atomic_uint64_t fallocate_count_ = 0;
  };

  auto server = std::make_shared<PassthroughFallocateServer>();
  std::shared_ptr<File> pt_file = server->fs().AddFileAtRoot("passthrough_file");
  ASSERT_TRUE(pt_file);
  pt_file->SetSize(0);
  pt_file->SetPermissions(0666);
  pt_file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

  ASSERT_TRUE(Mount(server));
  server->WaitForInit();
  if (!server->kernel_supports_passthrough()) {
    GTEST_SKIP() << "FUSE passthrough is not supported by the kernel";
  }

  char backing_path[] = "/tmp/fuse_falloc_backing_XXXXXX";
  int backing_fd_raw = mkstemp(backing_path);
  ASSERT_GE(backing_fd_raw, 0) << strerror(errno);
  fbl::unique_fd backing_fd(backing_fd_raw);
  unlink(backing_path);

  int passthrough_id =
      ioctl(server->fuse_fd().get(), FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2, &backing_fd_raw);
  ASSERT_GT(passthrough_id, 0) << strerror(errno);
  server->SetPassthrough(pt_file, static_cast<uint32_t>(passthrough_id));
  server->SetBackingFd(pt_file, backing_fd.get());

  std::string pt_path = GetMountDir() + "/passthrough_file";
  fbl::unique_fd pt_client_fd(open(pt_path.c_str(), O_RDWR));
  ASSERT_TRUE(pt_client_fd.is_valid()) << strerror(errno);

  ASSERT_EQ(fallocate(pt_client_fd.get(), 0, 0, 16384), 0) << strerror(errno);
  ASSERT_EQ(fallocate(pt_client_fd.get(), FALLOC_FL_KEEP_SIZE, 16384, 8192), 0) << strerror(errno);
  // fallocate is not passed through; the daemon updates the backing file.
  EXPECT_EQ(server->FallocateCount(), 2u);

  struct stat backing_st = {};
  ASSERT_EQ(fstat(backing_fd.get(), &backing_st), 0) << strerror(errno);
  EXPECT_EQ(backing_st.st_size, 16384);

  struct stat fuse_st = {};
  ASSERT_EQ(fstat(pt_client_fd.get(), &fuse_st), 0) << strerror(errno);
  EXPECT_EQ(fuse_st.st_size, 16384);
}

TEST_F(FuseServerTest, FtruncateSendsFileHandle) {
  class FtruncateServer : public PassthroughMmapServer {
   public:
    void SetRejectSetAttr(bool reject) { reject_setattr_.store(reject, std::memory_order_relaxed); }
    uint32_t LastValidFlags() const { return last_valid_.load(std::memory_order_relaxed); }
    uint64_t LastFh() const { return last_fh_.load(std::memory_order_relaxed); }

    testing::AssertionResult HandleSetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_setattr_in* setattr_in) override {
      last_valid_.store(setattr_in->valid, std::memory_order_relaxed);
      last_fh_.store(setattr_in->fh, std::memory_order_relaxed);
      if (reject_setattr_.load(std::memory_order_relaxed)) {
        return WriteDataFreeResponse(in_header, -EPERM);
      }
      return PassthroughMmapServer::HandleSetAttr(node, in_header, setattr_in);
    }

   private:
    std::atomic_bool reject_setattr_ = false;
    std::atomic_uint32_t last_valid_ = 0;
    std::atomic_uint64_t last_fh_ = 0;
  };

  auto server = std::make_shared<FtruncateServer>();
  std::shared_ptr<File> non_pt_file = server->fs().AddFileAtRoot("non_pt_file");
  ASSERT_TRUE(non_pt_file);
  non_pt_file->SetSize(4096);
  non_pt_file->SetPermissions(0666);

  std::shared_ptr<File> pt_file = server->fs().AddFileAtRoot("pt_file");
  ASSERT_TRUE(pt_file);
  pt_file->SetSize(4096);
  pt_file->SetPermissions(0666);

  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  // 1. Non-passthrough ftruncate must pass FATTR_SIZE | FATTR_FH and open_out.fh, while
  // path-based truncate must omit FATTR_FH.
  std::string non_pt_path = GetMountDir() + "/non_pt_file";
  fbl::unique_fd non_pt_fd(open(non_pt_path.c_str(), O_RDWR));
  ASSERT_TRUE(non_pt_fd.is_valid()) << strerror(errno);
  ASSERT_EQ(ftruncate(non_pt_fd.get(), 1024), 0) << strerror(errno);
  EXPECT_EQ(server->LastValidFlags() & (FATTR_SIZE | FATTR_FH),
            static_cast<uint32_t>(FATTR_SIZE | FATTR_FH));
  EXPECT_GT(server->LastFh(), 0u);
  ASSERT_EQ(truncate(non_pt_path.c_str(), 2048), 0) << strerror(errno);
  EXPECT_EQ(server->LastValidFlags() & (FATTR_SIZE | FATTR_FH), static_cast<uint32_t>(FATTR_SIZE));

  if (!server->kernel_supports_passthrough()) {
    return;
  }

  // 2. Passthrough ftruncate is sent to the daemon without resizing the backing file directly.
  char backing_path[] = "/tmp/fuse_ftrunc_backing_XXXXXX";
  int backing_fd_raw = mkstemp(backing_path);
  ASSERT_GE(backing_fd_raw, 0) << strerror(errno);
  fbl::unique_fd backing_fd(backing_fd_raw);
  unlink(backing_path);
  ASSERT_EQ(ftruncate(backing_fd.get(), 4096), 0) << strerror(errno);

  int passthrough_id =
      ioctl(server->fuse_fd().get(), FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2, &backing_fd_raw);
  ASSERT_GT(passthrough_id, 0) << strerror(errno);
  server->SetPassthrough(pt_file, static_cast<uint32_t>(passthrough_id));

  std::string pt_path = GetMountDir() + "/pt_file";
  fbl::unique_fd pt_fd(open(pt_path.c_str(), O_RDWR));
  ASSERT_TRUE(pt_fd.is_valid()) << strerror(errno);

  server->SetRejectSetAttr(true);
  EXPECT_EQ(ftruncate(pt_fd.get(), 0), -1);
  EXPECT_EQ(errno, EPERM);
  struct stat backing_st = {};
  ASSERT_EQ(fstat(backing_fd.get(), &backing_st), 0) << strerror(errno);
  EXPECT_EQ(backing_st.st_size, 4096);

  server->SetRejectSetAttr(false);
  ASSERT_EQ(ftruncate(pt_fd.get(), 512), 0) << strerror(errno);
  EXPECT_EQ(server->LastValidFlags() & (FATTR_SIZE | FATTR_FH),
            static_cast<uint32_t>(FATTR_SIZE | FATTR_FH));
  ASSERT_EQ(fstat(backing_fd.get(), &backing_st), 0) << strerror(errno);
  EXPECT_EQ(backing_st.st_size, 4096);
}

TEST_F(FuseServerTest, AttrTimestampsClampedAndNegativeSupported) {
  class TimestampAttrServer : public FuseServer {
   public:
    void SetExtremeNodeId(uint64_t nodeid) { extreme_nodeid_ = nodeid; }

   protected:
    testing::AssertionResult HandleLookup(const std::shared_ptr<Node>& dir_node,
                                          const struct fuse_in_header& in_header,
                                          const char* name) override {
      fuse_entry_out entry_out = {};
      if (!HandleLookupInner(dir_node, in_header, name, entry_out)) {
        return testing::AssertionSuccess();
      }
      PopulateCustomAttr(name, entry_out.attr, entry_out.attr_valid, entry_out.attr_valid_nsec,
                         entry_out.entry_valid, entry_out.entry_valid_nsec);
      return WriteStructResponse(in_header, entry_out);
    }

    testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_getattr_in* getattr_in) override {
      if (in_header.nodeid == FUSE_ROOT_ID) {
        return FuseServer::HandleGetAttr(node, in_header, getattr_in);
      }
      fuse_attr_out attr_out = {};
      node->PopulateAttr(attr_out);
      uint64_t dummy_entry_valid = 0;
      uint32_t dummy_entry_valid_nsec = 0;
      PopulateCustomAttr(in_header.nodeid == extreme_nodeid_ ? "extreme" : "clamped", attr_out.attr,
                         attr_out.attr_valid, attr_out.attr_valid_nsec, dummy_entry_valid,
                         dummy_entry_valid_nsec);
      return WriteStructResponse(in_header, attr_out);
    }

   private:
    static void PopulateCustomAttr(const char* name, fuse_attr& attr, uint64_t& attr_valid,
                                   uint32_t& attr_valid_nsec, uint64_t& entry_valid,
                                   uint32_t& entry_valid_nsec) {
      attr_valid = 0;
      attr_valid_nsec = 2'000'000'000u;
      entry_valid = std::numeric_limits<uint64_t>::max();
      entry_valid_nsec = std::numeric_limits<uint32_t>::max();
      if (strcmp(name, "extreme") == 0) {
        attr.mode = S_IFREG | 0644;
        attr.atime = static_cast<uint64_t>(std::numeric_limits<int64_t>::max());
        attr.atimensec = 999'999'999u;
        attr.mtime = static_cast<uint64_t>(std::numeric_limits<int64_t>::min());
        attr.mtimensec = 123u;
        attr.ctime = 0;
        attr.ctimensec = 1'000'000'000u;
      } else {
        // Upper 16 mode bits are ignored by Linux FUSE (`(S_IFMT | 07777)` mask).
        attr.mode = 0x12340000u | static_cast<uint32_t>(S_IFREG) | 0640u;
        attr.size = 5;
        attr.blocks = std::numeric_limits<uint64_t>::max();
        attr.nlink = std::numeric_limits<uint32_t>::max();
        attr.atime = static_cast<uint64_t>(-10);
        attr.atimensec = 500'000'000u;
        attr.mtime = 200;
        attr.mtimensec = 1'500'000'000u;
        attr.ctime = 300;
        attr.ctimensec = std::numeric_limits<uint32_t>::max();
      }
    }

    uint64_t extreme_nodeid_ = 0;
  };

  auto server = std::make_shared<TimestampAttrServer>();
  server->fs().AddFileAtRoot("clamped");
  std::shared_ptr<File> extreme_file = server->fs().AddFileAtRoot("extreme");
  fuse_entry_out extreme_entry = {};
  extreme_file->PopulateEntry(extreme_entry);
  server->SetExtremeNodeId(extreme_entry.nodeid);

  ASSERT_TRUE(Mount(server));

  std::string clamped_path = GetMountDir() + "/clamped";
  struct stat64 st = {};
  ASSERT_THAT(fstatat64(AT_FDCWD, clamped_path.c_str(), &st, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0640));
  EXPECT_EQ(st.st_size, 5);
  EXPECT_EQ(static_cast<uint64_t>(st.st_blocks), std::numeric_limits<uint64_t>::max());
  EXPECT_EQ(st.st_nlink, std::numeric_limits<uint32_t>::max());
  EXPECT_EQ(st.st_atim.tv_sec, -10);
  EXPECT_EQ(st.st_atim.tv_nsec, 500'000'000);
  EXPECT_EQ(st.st_mtim.tv_sec, 200);
  EXPECT_EQ(st.st_mtim.tv_nsec, 999'999'999);
  EXPECT_EQ(st.st_ctim.tv_sec, 300);
  EXPECT_EQ(st.st_ctim.tv_nsec, 999'999'999);

  struct statx stx = {};
  ASSERT_THAT(syscall(SYS_statx, AT_FDCWD, clamped_path.c_str(), AT_SYMLINK_NOFOLLOW,
                      STATX_BASIC_STATS, &stx),
              SyscallSucceeds());
  EXPECT_EQ(stx.stx_mode, static_cast<uint16_t>(S_IFREG | 0640));
  EXPECT_EQ(stx.stx_blocks, std::numeric_limits<uint64_t>::max());
  EXPECT_EQ(stx.stx_nlink, std::numeric_limits<uint32_t>::max());
  EXPECT_EQ(stx.stx_atime.tv_sec, -10);
  EXPECT_EQ(stx.stx_atime.tv_nsec, 500'000'000u);
  EXPECT_EQ(stx.stx_mtime.tv_sec, 200);
  EXPECT_EQ(stx.stx_mtime.tv_nsec, 999'999'999u);
  EXPECT_EQ(stx.stx_ctime.tv_sec, 300);
  EXPECT_EQ(stx.stx_ctime.tv_nsec, 999'999'999u);

  // Extreme int64 sec values must not fail with EINVAL.
  std::string extreme_path = GetMountDir() + "/extreme";
  struct statx extreme_stx = {};
  ASSERT_THAT(syscall(SYS_statx, AT_FDCWD, extreme_path.c_str(), AT_SYMLINK_NOFOLLOW,
                      STATX_BASIC_STATS, &extreme_stx),
              SyscallSucceeds());
  EXPECT_GT(extreme_stx.stx_atime.tv_sec, 0);
  EXPECT_LT(extreme_stx.stx_mtime.tv_sec, 0);
  EXPECT_EQ(extreme_stx.stx_ctime.tv_sec, 0);
  EXPECT_EQ(extreme_stx.stx_ctime.tv_nsec, 999'999'999u);
}

TEST_F(FuseServerTest, InvalidAttrRejectedWithEio) {
  class InvalidAttrServer : public FuseServer {
   public:
    uint64_t MknodCount() const { return mknod_count_.load(std::memory_order_relaxed); }
    uint64_t ReleaseCount() const { return release_count_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleLookup(const std::shared_ptr<Node>& dir_node,
                                          const struct fuse_in_header& in_header,
                                          const char* name) override {
      fuse_entry_out entry_out = {};
      if (!HandleLookupInner(dir_node, in_header, name, entry_out)) {
        return testing::AssertionSuccess();
      }
      if (strcmp(name, "zero_ifmt") == 0) {
        entry_out.attr.mode = 0644u;
      } else if (strcmp(name, "bad_ifmt") == 0) {
        entry_out.attr.mode = 0170000u | 0644u;
      } else if (strcmp(name, "overflow_size") == 0) {
        entry_out.attr.size = static_cast<uint64_t>(std::numeric_limits<int64_t>::max()) + 1;
      } else if (strcmp(name, "max_valid_size") == 0) {
        entry_out.attr.size = static_cast<uint64_t>(std::numeric_limits<int64_t>::max());
      } else if (strcmp(name, "root_nodeid") == 0) {
        entry_out.nodeid = FUSE_ROOT_ID;
      }
      return WriteStructResponse(in_header, entry_out);
    }

    testing::AssertionResult HandleMkdir(const std::shared_ptr<Node>& dir_node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_mkdir_in* mkdir_in,
                                         const char* name) override {
      const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
      if (!dir) {
        return WriteDataFreeResponse(in_header, -ENOTDIR);
      }
      fuse_entry_out entry_out = {};
      if (strcmp(name, "wrong_dir") == 0) {
        // Return a regular file mode instead of S_IFDIR to verify type mismatch rejection.
        std::shared_ptr<File> node = fs().AddFileAt(dir, std::string(name));
        node->PopulateEntry(entry_out);
      } else {
        std::shared_ptr<Directory> node = fs().AddDirAt(dir, std::string(name));
        node->PopulateEntry(entry_out);
        if (strcmp(name, "zero_dir") == 0) {
          entry_out.nodeid = 0;
        } else if (strcmp(name, "root_dir") == 0) {
          entry_out.nodeid = FUSE_ROOT_ID;
        }
      }
      return WriteStructResponse(in_header, entry_out);
    }

    testing::AssertionResult HandleCreate(const std::shared_ptr<Node>& dir_node,
                                          const struct fuse_in_header& in_header,
                                          const struct fuse_create_in* create_in,
                                          const char* name) override {
      const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
      if (!dir) {
        return WriteDataFreeResponse(in_header, -ENOTDIR);
      }
      struct response {
        fuse_entry_out entry_out;
        fuse_open_out open_out;
      } response = {};
      if (strcmp(name, "wrong_file") == 0) {
        // Return a directory mode instead of S_IFREG to verify type mismatch rejection.
        std::shared_ptr<Directory> node = fs().AddDirAt(dir, std::string(name));
        node->PopulateEntry(response.entry_out);
      } else if (strcmp(name, "overflow_file") == 0) {
        std::shared_ptr<File> node = fs().AddFileAt(dir, std::string(name));
        node->PopulateEntry(response.entry_out);
        response.entry_out.attr.size =
            static_cast<uint64_t>(std::numeric_limits<int64_t>::max()) + 1;
      } else if (strcmp(name, "zero_file") == 0 || strcmp(name, "root_file") == 0) {
        std::shared_ptr<File> node = fs().AddFileAt(dir, std::string(name));
        node->PopulateEntry(response.entry_out);
        response.entry_out.nodeid = strcmp(name, "zero_file") == 0 ? 0 : FUSE_ROOT_ID;
      } else {
        ADD_FAILURE() << "Unexpected FUSE_CREATE for: " << name;
        return WriteDataFreeResponse(in_header, -EIO);
      }
      response.open_out.fh = GetNextFileHandle();
      return WriteStructResponse(in_header, response);
    }

    testing::AssertionResult HandleRelease(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_release_in* release_in) override {
      release_count_.fetch_add(1, std::memory_order_relaxed);
      return FuseServer::HandleRelease(node, in_header, release_in);
    }

    testing::AssertionResult HandleMknod(const std::shared_ptr<Node>& dir_node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_mknod_in* mknod_in,
                                         const char* name) override {
      mknod_count_.fetch_add(1, std::memory_order_relaxed);
      const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
      if (!dir) {
        return WriteDataFreeResponse(in_header, -ENOTDIR);
      }
      std::shared_ptr<File> node = fs().AddFileAt(dir, std::string(name));
      fuse_entry_out entry_out = {};
      node->PopulateEntry(entry_out);
      if (strcmp(name, "wrong_fifo") == 0) {
        // Return S_IFREG instead of S_IFIFO.
        entry_out.attr.mode = static_cast<uint32_t>(S_IFREG) | 0644u;
      } else {
        entry_out.attr.mode = static_cast<uint32_t>(S_IFIFO) | 0644u;
        if (strcmp(name, "zero_fifo") == 0) {
          entry_out.nodeid = 0;
        } else if (strcmp(name, "root_fifo") == 0) {
          entry_out.nodeid = FUSE_ROOT_ID;
        }
      }
      return WriteStructResponse(in_header, entry_out);
    }

    testing::AssertionResult HandleSymlink(const std::shared_ptr<Node>& dir_node,
                                           const struct fuse_in_header& in_header, const char* name,
                                           const char* target) override {
      const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
      if (!dir) {
        return WriteDataFreeResponse(in_header, -ENOTDIR);
      }
      std::shared_ptr<File> node = fs().AddFileAt(dir, std::string(name));
      fuse_entry_out entry_out = {};
      node->PopulateEntry(entry_out);
      if (strcmp(name, "wrong_symlink") == 0) {
        // Return S_IFREG instead of S_IFLNK.
        entry_out.attr.mode = static_cast<uint32_t>(S_IFREG) | 0644u;
      } else {
        entry_out.attr.mode = static_cast<uint32_t>(S_IFLNK) | 0777u;
        if (strcmp(name, "zero_symlink") == 0) {
          entry_out.nodeid = 0;
        } else if (strcmp(name, "root_symlink") == 0) {
          entry_out.nodeid = FUSE_ROOT_ID;
        }
      }
      return WriteStructResponse(in_header, entry_out);
    }

    testing::AssertionResult HandleLink(const std::shared_ptr<Node>& dir_node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_link_in* link_in,
                                        const char* name) override {
      auto target_node = fs().Lookup(link_in->oldnodeid);
      if (!target_node) {
        return WriteDataFreeResponse(in_header, -ENOENT);
      }
      fuse_entry_out entry_out = {};
      target_node->PopulateEntry(entry_out);
      if (strcmp(name, "wrong_link") == 0) {
        entry_out.attr.mode = static_cast<uint32_t>(S_IFIFO) | 0644u;
      } else if (strcmp(name, "zero_link") == 0) {
        entry_out.nodeid = 0;
      } else if (strcmp(name, "root_link") == 0) {
        entry_out.nodeid = FUSE_ROOT_ID;
      }
      return WriteStructResponse(in_header, entry_out);
    }

   private:
    std::atomic_uint64_t mknod_count_ = 0;
    std::atomic_uint64_t release_count_ = 0;
  };

  auto server = std::make_shared<InvalidAttrServer>();
  server->fs().AddFileAtRoot("zero_ifmt");
  server->fs().AddFileAtRoot("bad_ifmt");
  server->fs().AddFileAtRoot("overflow_size");
  server->fs().AddFileAtRoot("root_nodeid");
  std::shared_ptr<File> max_valid_file = server->fs().AddFileAtRoot("max_valid_size");
  max_valid_file->SetAttrValidDuration(60);
  std::shared_ptr<File> link_target = server->fs().AddFileAtRoot("link_target");
  link_target->SetEntryValidDuration(60);
  link_target->SetAttrValidDuration(60);

  ASSERT_TRUE(Mount(server));

  struct stat64 st = {};
  EXPECT_THAT(fstatat64(AT_FDCWD, (GetMountDir() + "/zero_ifmt").c_str(), &st, AT_SYMLINK_NOFOLLOW),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(fstatat64(AT_FDCWD, (GetMountDir() + "/bad_ifmt").c_str(), &st, AT_SYMLINK_NOFOLLOW),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(
      fstatat64(AT_FDCWD, (GetMountDir() + "/overflow_size").c_str(), &st, AT_SYMLINK_NOFOLLOW),
      SyscallFailsWithErrno(EIO));

  ASSERT_THAT(
      fstatat64(AT_FDCWD, (GetMountDir() + "/max_valid_size").c_str(), &st, AT_SYMLINK_NOFOLLOW),
      SyscallSucceeds());
  EXPECT_EQ(st.st_size, std::numeric_limits<int64_t>::max());

  EXPECT_THAT(mkdir((GetMountDir() + "/wrong_dir").c_str(), 0755), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(mkdir((GetMountDir() + "/zero_dir").c_str(), 0755), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(mkdir((GetMountDir() + "/root_dir").c_str(), 0755), SyscallFailsWithErrno(EIO));

  EXPECT_THAT(open((GetMountDir() + "/wrong_file").c_str(), O_CREAT | O_RDWR, 0644),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(open((GetMountDir() + "/overflow_file").c_str(), O_CREAT | O_RDWR, 0644),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(open((GetMountDir() + "/zero_file").c_str(), O_CREAT | O_RDWR, 0644),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(open((GetMountDir() + "/root_file").c_str(), O_CREAT | O_RDWR, 0644),
              SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->ReleaseCount(), 0u);

  EXPECT_THAT(mkfifo((GetMountDir() + "/wrong_fifo").c_str(), 0644), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(mkfifo((GetMountDir() + "/zero_fifo").c_str(), 0644), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(mkfifo((GetMountDir() + "/root_fifo").c_str(), 0644), SyscallFailsWithErrno(EIO));
  ASSERT_THAT(mkfifo((GetMountDir() + "/valid_fifo").c_str(), 0644), SyscallSucceeds());
  EXPECT_EQ(server->MknodCount(), 4u);

  EXPECT_THAT(symlink("target", (GetMountDir() + "/wrong_symlink").c_str()),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(symlink("target", (GetMountDir() + "/zero_symlink").c_str()),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(symlink("target", (GetMountDir() + "/root_symlink").c_str()),
              SyscallFailsWithErrno(EIO));

  std::string link_target_path = GetMountDir() + "/link_target";
  EXPECT_THAT(link(link_target_path.c_str(), (GetMountDir() + "/wrong_link").c_str()),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(link(link_target_path.c_str(), (GetMountDir() + "/zero_link").c_str()),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(link(link_target_path.c_str(), (GetMountDir() + "/root_link").c_str()),
              SyscallFailsWithErrno(EIO));

  // Keep the FUSE_ROOT_ID lookup check last because Linux marks the mount root inode bad when a
  // lookup returns `FUSE_ROOT_ID` with a non-directory mode.
  EXPECT_THAT(
      fstatat64(AT_FDCWD, (GetMountDir() + "/root_nodeid").c_str(), &st, AT_SYMLINK_NOFOLLOW),
      SyscallFailsWithErrno(EIO));
}

TEST_F(FuseServerTest, FsyncAndFdatasyncIgnoreEnosys) {
  class EnosysFsyncServer : public FuseServer {
   public:
    int fsync_calls() const { return fsync_calls_.load(std::memory_order_relaxed); }
    int fsyncdir_calls() const { return fsyncdir_calls_.load(std::memory_order_relaxed); }
    uint32_t last_fsync_flags() const { return last_fsync_flags_.load(std::memory_order_relaxed); }
    void SetFsyncError(int err) { fsync_error_.store(err, std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleFsync(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_fsync_in* fsync_in) override {
      if (in_header.opcode == FUSE_FSYNC) {
        fsync_calls_.fetch_add(1, std::memory_order_relaxed);
      } else if (in_header.opcode == FUSE_FSYNCDIR) {
        fsyncdir_calls_.fetch_add(1, std::memory_order_relaxed);
      }
      last_fsync_flags_.store(fsync_in->fsync_flags, std::memory_order_relaxed);
      int err = fsync_error_.load(std::memory_order_relaxed);
      if (err != 0) {
        return WriteDataFreeResponse(in_header, err);
      }
      return FuseServer::HandleFsync(node, in_header, fsync_in);
    }

   private:
    std::atomic_int fsync_calls_ = 0;
    std::atomic_int fsyncdir_calls_ = 0;
    std::atomic<uint32_t> last_fsync_flags_ = std::numeric_limits<uint32_t>::max();
    std::atomic_int fsync_error_ = 0;
  };

  auto server = std::make_shared<EnosysFsyncServer>();
  std::shared_ptr<File> file1 = server->fs().AddFileAtRoot("sync_enosys_file1");
  ASSERT_TRUE(file1);
  file1->SetPermissions(0666);
  std::shared_ptr<File> file2 = server->fs().AddFileAtRoot("sync_enosys_file2");
  ASSERT_TRUE(file2);
  file2->SetPermissions(0666);
  std::shared_ptr<Directory> subdir = server->fs().AddDirAtRoot("sync_enosys_dir");
  ASSERT_TRUE(subdir);

  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  const std::string path1 = GetMountDir() + "/sync_enosys_file1";
  fbl::unique_fd fd1(open(path1.c_str(), O_RDWR));
  ASSERT_TRUE(fd1.is_valid()) << strerror(errno);

  const std::string path2 = GetMountDir() + "/sync_enosys_file2";
  fbl::unique_fd fd2(open(path2.c_str(), O_RDWR));
  ASSERT_TRUE(fd2.is_valid()) << strerror(errno);

  fbl::unique_fd dir_fd(open(GetMountDir().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(dir_fd.is_valid()) << strerror(errno);

  const std::string subdir_path = GetMountDir() + "/sync_enosys_dir";
  fbl::unique_fd subdir_fd(open(subdir_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(subdir_fd.is_valid()) << strerror(errno);

  // Non-ENOSYS errors propagate and are not cached on files or directories.
  server->SetFsyncError(-EIO);
  EXPECT_THAT(fsync(fd1.get()), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->fsync_calls(), 1);
  EXPECT_EQ(server->fsyncdir_calls(), 0);
  EXPECT_EQ(server->last_fsync_flags(), 0u);
  EXPECT_THAT(fdatasync(fd1.get()), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->fsync_calls(), 2);
  EXPECT_EQ(server->fsyncdir_calls(), 0);
  EXPECT_EQ(server->last_fsync_flags(), static_cast<uint32_t>(FUSE_FSYNC_FDATASYNC));

  EXPECT_THAT(fsync(dir_fd.get()), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->fsync_calls(), 2);
  EXPECT_EQ(server->fsyncdir_calls(), 1);
  EXPECT_EQ(server->last_fsync_flags(), 0u);
  EXPECT_THAT(fdatasync(dir_fd.get()), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->fsync_calls(), 2);
  EXPECT_EQ(server->fsyncdir_calls(), 2);
  EXPECT_EQ(server->last_fsync_flags(), static_cast<uint32_t>(FUSE_FSYNC_FDATASYNC));

  // Switch back to the default -ENOSYS handler.
  server->SetFsyncError(0);
  EXPECT_EQ(fsync(fd1.get()), 0) << strerror(errno);
  EXPECT_EQ(server->fsync_calls(), 3);
  EXPECT_EQ(server->fsyncdir_calls(), 2);

  // Subsequent fsync/fdatasync calls across files on the same mount skip FUSE_FSYNC.
  EXPECT_EQ(fsync(fd1.get()), 0) << strerror(errno);
  EXPECT_EQ(fdatasync(fd1.get()), 0) << strerror(errno);
  EXPECT_EQ(fsync(fd2.get()), 0) << strerror(errno);
  EXPECT_EQ(fdatasync(fd2.get()), 0) << strerror(errno);
  EXPECT_EQ(server->fsync_calls(), 3);
  EXPECT_EQ(server->fsyncdir_calls(), 2);

  // FUSE_FSYNCDIR ENOSYS is cached independently from FUSE_FSYNC.
  EXPECT_EQ(fsync(dir_fd.get()), 0) << strerror(errno);
  EXPECT_EQ(server->fsync_calls(), 3);
  EXPECT_EQ(server->fsyncdir_calls(), 3);

  // Subsequent fsync/fdatasync calls across directories on the same mount skip FUSE_FSYNCDIR.
  EXPECT_EQ(fsync(dir_fd.get()), 0) << strerror(errno);
  EXPECT_EQ(fdatasync(dir_fd.get()), 0) << strerror(errno);
  EXPECT_EQ(fsync(subdir_fd.get()), 0) << strerror(errno);
  EXPECT_EQ(fdatasync(subdir_fd.get()), 0) << strerror(errno);
  EXPECT_EQ(server->fsync_calls(), 3);
  EXPECT_EQ(server->fsyncdir_calls(), 3);
}

namespace {

ssize_t SendNotifyInvalInode(int fuse_fd, uint64_t nodeid) {
  struct {
    fuse_out_header header;
    fuse_notify_inval_inode_out out;
  } msg = {
      .header = {
          .len = sizeof(msg),
          .error = FUSE_NOTIFY_INVAL_INODE,
          .unique = 0,
      },
      .out = {
          .ino = nodeid,
          .off = 0,
          .len = 0,
      },
  };
  return HANDLE_EINTR(write(fuse_fd, &msg, sizeof(msg)));
}

ssize_t SendNotifyInvalEntry(int fuse_fd, uint64_t parent, std::string_view name, uint32_t flags) {
  std::vector<uint8_t> buf(sizeof(fuse_out_header) + sizeof(fuse_notify_inval_entry_out) +
                           name.size() + 1);
  fuse_out_header header = {
      .len = static_cast<uint32_t>(buf.size()),
      .error = FUSE_NOTIFY_INVAL_ENTRY,
      .unique = 0,
  };
  // Older sysroot <linux/fuse.h> names the flags field `padding`.
  struct NotifyInvalEntryOut {
    uint64_t parent;
    uint32_t namelen;
    uint32_t flags;
  } out = {
      .parent = parent,
      .namelen = static_cast<uint32_t>(name.size()),
      .flags = flags,
  };
  static_assert(sizeof(NotifyInvalEntryOut) == sizeof(fuse_notify_inval_entry_out));
  memcpy(buf.data(), &header, sizeof(header));
  memcpy(buf.data() + sizeof(header), &out, sizeof(out));
  memcpy(buf.data() + sizeof(header) + sizeof(out), name.data(), name.size());
  buf.back() = '\0';
  return HANDLE_EINTR(write(fuse_fd, buf.data(), buf.size()));
}

}  // namespace

TEST_F(FuseServerTest, NotifyInvalEntryEvictsCachedDentryAndParentAttrs) {
  auto server = std::make_shared<FuseServer>();
  auto dir = server->fs().AddDirAtRoot("dir");
  dir->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  dir->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  dir->SetPermissions(0755);

  auto root_file = server->fs().AddFileAtRoot("root_file");
  root_file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  root_file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

  auto sub_file = server->fs().AddFileAt(dir, "sub_file");
  sub_file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  sub_file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

  ASSERT_TRUE(Mount(server));

  std::string dir_path = GetMountDir() + "/dir";
  std::string root_file_path = GetMountDir() + "/root_file";
  std::string sub_file_path = dir_path + "/sub_file";

  struct stat st = {};
  ASSERT_THAT(stat(dir_path.c_str(), &st), SyscallSucceeds());
  const uint64_t dir_nodeid = st.st_ino;
  EXPECT_EQ(st.st_mode & 0777u, 0755u);

  ASSERT_THAT(stat(root_file_path.c_str(), &st), SyscallSucceeds());
  ASSERT_THAT(stat(sub_file_path.c_str(), &st), SyscallSucceeds());

  // Remove both files out-of-band on the daemon side and change parent dir permissions.
  // Because entry_valid and attr_valid are infinite, cached entries remain visible until notified.
  ASSERT_TRUE(server->fs().RootDir()->RemoveChild("root_file"));
  ASSERT_TRUE(dir->RemoveChild("sub_file"));
  dir->SetPermissions(0700);
  ASSERT_THAT(stat(root_file_path.c_str(), &st), SyscallSucceeds());
  ASSERT_THAT(stat(sub_file_path.c_str(), &st), SyscallSucceeds());

  const ssize_t root_expected = static_cast<ssize_t>(
      sizeof(fuse_out_header) + sizeof(fuse_notify_inval_entry_out) + sizeof("root_file"));
  EXPECT_EQ(SendNotifyInvalEntry(server->fuse_fd().get(), FUSE_ROOT_ID, "root_file", 0),
            root_expected)
      << strerror(errno);
  EXPECT_THAT(stat(root_file_path.c_str(), &st), SyscallFailsWithErrno(ENOENT));

  const ssize_t sub_expected = static_cast<ssize_t>(
      sizeof(fuse_out_header) + sizeof(fuse_notify_inval_entry_out) + sizeof("sub_file"));
  EXPECT_EQ(SendNotifyInvalEntry(server->fuse_fd().get(), dir_nodeid, "sub_file", 0), sub_expected)
      << strerror(errno);
  EXPECT_THAT(stat(sub_file_path.c_str(), &st), SyscallFailsWithErrno(ENOENT));

  // Parent directory cached attributes must also have been invalidated.
  ASSERT_THAT(stat(dir_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & 0777u, 0700u);

  // Recreating the evicted filename with O_CREAT | O_EXCL must now succeed.
  fbl::unique_fd created(open(sub_file_path.c_str(), O_CREAT | O_EXCL | O_RDWR, 0644));
  ASSERT_TRUE(created.is_valid()) << strerror(errno);
}

namespace {

TEST_F(FuseServerTest, NotifyInvalEntryRejectsMountOnEvictedDir) {
  auto server = std::make_shared<FuseServer>();
  auto dir = server->fs().AddDirAtRoot("dir");
  dir->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  dir->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

  ASSERT_TRUE(Mount(server));

  fbl::unique_fd dir_fd(open((GetMountDir() + "/dir").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_THAT(dir_fd.get(), SyscallSucceeds());

  test_helper::ScopedTempDir temp_dir;
  const std::string private_root = temp_dir.path() + "/private";
  auto private_mount =
      test_helper::ScopedMount::CreateDirAndMount("none", private_root, "tmpfs", 0, "");
  ASSERT_THAT(private_mount, SyscallResultIsOk());
  ASSERT_THAT(mount(nullptr, private_root.c_str(), nullptr, MS_PRIVATE, nullptr),
              SyscallSucceeds());

  const std::string src_dir = private_root + "/src";
  auto src_mount = test_helper::ScopedMount::CreateDirAndMount("none", src_dir, "tmpfs", 0, "");
  ASSERT_THAT(src_mount, SyscallResultIsOk());
  const std::string marker = src_dir + "/marker";
  ASSERT_TRUE(files::WriteFile(marker, "present"));

  const ssize_t expected = static_cast<ssize_t>(
      sizeof(fuse_out_header) + sizeof(fuse_notify_inval_entry_out) + sizeof("dir"));
  ASSERT_EQ(SendNotifyInvalEntry(server->fuse_fd().get(), FUSE_ROOT_ID, "dir", 0), expected)
      << strerror(errno);

  // Save and restore cwd instead of forking while the FUSE server thread is running.
  fbl::unique_fd orig_cwd(open(".", O_PATH | O_DIRECTORY));
  ASSERT_THAT(orig_cwd.get(), SyscallSucceeds());
  auto restore_cwd = fit::defer([&] { EXPECT_THAT(fchdir(orig_cwd.get()), SyscallSucceeds()); });

  ASSERT_THAT(fchdir(dir_fd.get()), SyscallSucceeds());
  EXPECT_THAT(mount("none", ".", "tmpfs", 0, nullptr), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(mount(marker.c_str(), ".", nullptr, MS_BIND, nullptr), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(mount(src_dir.c_str(), ".", nullptr, MS_MOVE, nullptr),
              SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(access(marker.c_str(), F_OK), SyscallSucceeds());
}

}  // namespace

TEST_F(FuseServerTest, NotifyInvalEntryExpireOnlyRevalidates) {
  auto server = std::make_shared<FuseServer>();
  auto dir = server->fs().AddDirAtRoot("dir");
  dir->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  auto file = server->fs().AddFileAt(dir, "expire_file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

  ASSERT_TRUE(Mount(server));

  std::string dir_path = GetMountDir() + "/dir";
  std::string file_path = dir_path + "/expire_file";
  struct stat st = {};
  ASSERT_THAT(stat(dir_path.c_str(), &st), SyscallSucceeds());
  const uint64_t dir_nodeid = st.st_ino;
  ASSERT_THAT(stat(file_path.c_str(), &st), SyscallSucceeds());

  ASSERT_TRUE(dir->RemoveChild("expire_file"));
  ASSERT_THAT(stat(file_path.c_str(), &st), SyscallSucceeds());

  // Expiring `dir` with FUSE_EXPIRE_ONLY forces revalidation without evicting its cached children
  // (unlike flags == 0, which evicts the subtree and would make `file_path` fail with ENOENT).
  const ssize_t dir_expected = static_cast<ssize_t>(
      sizeof(fuse_out_header) + sizeof(fuse_notify_inval_entry_out) + sizeof("dir"));
  EXPECT_EQ(SendNotifyInvalEntry(server->fuse_fd().get(), FUSE_ROOT_ID, "dir", FUSE_EXPIRE_ONLY),
            dir_expected)
      << strerror(errno);
  EXPECT_THAT(stat(file_path.c_str(), &st), SyscallSucceeds());

  // Expiring `expire_file` forces revalidation, which now sees it was removed.
  const ssize_t file_expected = static_cast<ssize_t>(
      sizeof(fuse_out_header) + sizeof(fuse_notify_inval_entry_out) + sizeof("expire_file"));
  EXPECT_EQ(
      SendNotifyInvalEntry(server->fuse_fd().get(), dir_nodeid, "expire_file", FUSE_EXPIRE_ONLY),
      file_expected)
      << strerror(errno);
  EXPECT_THAT(stat(file_path.c_str(), &st), SyscallFailsWithErrno(ENOENT));
}

TEST_F(FuseServerTest, NotifyInvalEntryErrors) {
  auto server = std::make_shared<FuseServer>();
  auto dir = server->fs().AddDirAtRoot("dir");
  dir->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  auto file = server->fs().AddFileAt(dir, "file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());

  ASSERT_TRUE(Mount(server));

  struct stat st = {};
  ASSERT_THAT(stat((GetMountDir() + "/dir").c_str(), &st), SyscallSucceeds());
  const uint64_t dir_nodeid = st.st_ino;
  ASSERT_THAT(stat((GetMountDir() + "/dir/file").c_str(), &st), SyscallSucceeds());
  const uint64_t file_nodeid = st.st_ino;

  const int fd = server->fuse_fd().get();
  EXPECT_THAT(SendNotifyInvalEntry(fd, dir_nodeid, "missing", 0), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(SendNotifyInvalEntry(fd, 999999, "file", 0), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(SendNotifyInvalEntry(fd, file_nodeid, "x", 0), SyscallFailsWithErrno(ENOTDIR));
  EXPECT_THAT(SendNotifyInvalEntry(fd, dir_nodeid, std::string(1025, 'a'), 0),
              SyscallFailsWithErrno(ENAMETOOLONG));

  fuse_out_header truncated = {
      .len = sizeof(fuse_out_header),
      .error = FUSE_NOTIFY_INVAL_ENTRY,
      .unique = 0,
  };
  EXPECT_THAT(HANDLE_EINTR(write(fd, &truncated, sizeof(truncated))),
              SyscallFailsWithErrno(EINVAL));
  fuse_out_header invalid_code = {
      .len = sizeof(fuse_out_header),
      .error = 0,
      .unique = 0,
  };
  EXPECT_THAT(HANDLE_EINTR(write(fd, &invalid_code, sizeof(invalid_code))),
              SyscallFailsWithErrno(EINVAL));
}

TEST_F(FuseServerTest, NotifyInvalInodeInvalidatesCachedAttributes) {
  auto server = std::make_shared<FuseServer>();
  auto file = server->fs().AddFileAtRoot("file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetSize(123);

  ASSERT_TRUE(Mount(server));

  std::string path = GetMountDir() + "/file";
  struct stat st = {};
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  const uint64_t nodeid = st.st_ino;
  EXPECT_EQ(st.st_size, 123);

  // Update size out-of-band; cached attributes keep reporting the old size until invalidated.
  file->SetSize(456);
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 123);

  struct {
    fuse_out_header header;
    fuse_notify_inval_inode_out out;
  } msg = {
      .header = {
          .len = sizeof(msg),
          .error = FUSE_NOTIFY_INVAL_INODE,
          .unique = 0,
      },
      .out = {
          .ino = nodeid,
          .off = 0,
          .len = 0,
      },
  };
  ASSERT_EQ(HANDLE_EINTR(write(server->fuse_fd().get(), &msg, sizeof(msg))),
            static_cast<ssize_t>(sizeof(msg)))
      << strerror(errno);

  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 456);

  msg.out.ino = 999999;
  EXPECT_THAT(HANDLE_EINTR(write(server->fuse_fd().get(), &msg, sizeof(msg))),
              SyscallFailsWithErrno(ENOENT));

  fuse_out_header short_msg = {
      .len = sizeof(short_msg),
      .error = FUSE_NOTIFY_INVAL_INODE,
      .unique = 0,
  };
  EXPECT_THAT(HANDLE_EINTR(write(server->fuse_fd().get(), &short_msg, sizeof(short_msg))),
              SyscallFailsWithErrno(EINVAL));
}

TEST_F(FuseServerTest, NotifyInvalInodeRacesWithInFlightGetAttr) {
  class InFlightGetAttrServer : public FuseServer {
   public:
    void SetTargetNodeId(uint64_t nodeid) {
      target_nodeid_.store(nodeid, std::memory_order_relaxed);
    }

   protected:
    testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_getattr_in* getattr_in) override {
      if (in_header.nodeid == target_nodeid_.load(std::memory_order_relaxed) &&
          !injected_.exchange(true, std::memory_order_relaxed)) {
        // Snapshot the stale attributes (size 123, attr_valid = MAX) before the concurrent update.
        fuse_attr_out stale_attr = {};
        node->PopulateAttr(stale_attr);
        // Update size out-of-band and send INVAL_INODE while this GETATTR is still in flight.
        node->SetSize(456);
        const ssize_t expected =
            static_cast<ssize_t>(sizeof(fuse_out_header) + sizeof(fuse_notify_inval_inode_out));
        if (SendNotifyInvalInode(fuse_fd().get(), in_header.nodeid) != expected) {
          const int err = errno;
          (void)WriteDataFreeResponse(in_header, -EIO);
          return testing::AssertionFailure() << "INVAL_INODE failed: " << strerror(err);
        }
        return WriteStructResponse(in_header, stale_attr);
      }
      return FuseServer::HandleGetAttr(node, in_header, getattr_in);
    }

   private:
    std::atomic<uint64_t> target_nodeid_{0};
    std::atomic<bool> injected_{false};
  };

  auto server = std::make_shared<InFlightGetAttrServer>();
  auto file = server->fs().AddFileAtRoot("file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetSize(123);

  ASSERT_TRUE(Mount(server));

  std::string path = GetMountDir() + "/file";
  struct stat st = {};
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  const uint64_t nodeid = st.st_ino;
  EXPECT_EQ(st.st_size, 123);

  // Trigger a fresh GETATTR during which the daemon mutates the file and sends INVAL_INODE before
  // replying with the pre-invalidation attributes.
  server->SetTargetNodeId(nodeid);
  const ssize_t expected_inval =
      static_cast<ssize_t>(sizeof(fuse_out_header) + sizeof(fuse_notify_inval_inode_out));
  ASSERT_EQ(SendNotifyInvalInode(server->fuse_fd().get(), nodeid), expected_inval)
      << strerror(errno);

  // The racing stat itself may still return the pre-invalidation size; only the follow-up stat
  // below proves the stale reply was not cached for attr_valid = MAX.
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());

  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 456);
}

namespace {

class HeldGetAttrServer : public FuseServer {
 public:
  void SetTargetNodeId(uint64_t nodeid) { target_nodeid_.store(nodeid, std::memory_order_relaxed); }

  void SetInvalOnHold(uint64_t new_size) {
    std::scoped_lock lock(mtx_);
    inval_new_size_ = new_size;
  }

  bool WaitForHeldGetAttr() {
    std::unique_lock lock(mtx_);
    if (!cv_.wait_for(lock, std::chrono::seconds(10), [this] { return notified_; })) {
      return false;
    }
    return held_header_.has_value();
  }

  testing::AssertionResult ReleaseHeldGetAttr() {
    fuse_in_header header = {};
    fuse_attr_out attr = {};
    {
      std::scoped_lock lock(mtx_);
      released_ = true;
      if (!held_header_.has_value()) {
        return testing::AssertionFailure() << "no held GETATTR to release";
      }
      header = *held_header_;
      held_header_.reset();
      attr = held_attr_;
    }
    return WriteStructResponse(header, attr);
  }

 protected:
  testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_getattr_in* getattr_in) override {
    if (in_header.nodeid == target_nodeid_.load(std::memory_order_relaxed) &&
        !captured_.exchange(true, std::memory_order_relaxed)) {
      fuse_attr_out stale_attr = {};
      node->PopulateAttr(stale_attr);
      std::optional<uint64_t> inval_new_size;
      {
        std::scoped_lock lock(mtx_);
        inval_new_size = inval_new_size_;
      }
      if (inval_new_size.has_value()) {
        node->SetSize(*inval_new_size);
        const ssize_t expected =
            static_cast<ssize_t>(sizeof(fuse_out_header) + sizeof(fuse_notify_inval_inode_out));
        if (SendNotifyInvalInode(fuse_fd().get(), in_header.nodeid) != expected) {
          const int err = errno;
          (void)WriteDataFreeResponse(in_header, -EIO);
          {
            std::scoped_lock lock(mtx_);
            notified_ = true;
          }
          cv_.notify_all();
          return testing::AssertionFailure() << "INVAL_INODE failed: " << strerror(err);
        }
      }
      bool already_released = false;
      {
        std::scoped_lock lock(mtx_);
        if (released_) {
          already_released = true;
        } else {
          held_header_ = in_header;
          held_attr_ = stale_attr;
        }
        notified_ = true;
      }
      cv_.notify_all();
      if (already_released) {
        return WriteStructResponse(in_header, stale_attr);
      }
      return testing::AssertionSuccess();
    }
    return FuseServer::HandleGetAttr(node, in_header, getattr_in);
  }

  testing::AssertionResult HandleSetAttr(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_setattr_in* setattr_in) override {
    if ((setattr_in->valid & FATTR_MODE) != 0) {
      node->SetPermissions(setattr_in->mode & 0777);
    }
    return FuseServer::HandleSetAttr(node, in_header, setattr_in);
  }

 private:
  std::atomic<uint64_t> target_nodeid_{0};
  std::atomic<bool> captured_{false};
  std::mutex mtx_;
  std::condition_variable cv_;
  std::optional<uint64_t> inval_new_size_;
  bool notified_ = false;
  bool released_ = false;
  std::optional<fuse_in_header> held_header_;
  fuse_attr_out held_attr_ = {};
};

}  // namespace

TEST_F(FuseServerTest, StaleGetAttrDoesNotClobberFreshAttributes) {
  auto server = std::make_shared<HeldGetAttrServer>();
  server->SetInvalOnHold(456);
  auto file = server->fs().AddFileAtRoot("file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetSize(123);

  ASSERT_TRUE(Mount(server));

  std::string path = GetMountDir() + "/file";
  struct stat st = {};
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  const uint64_t nodeid = st.st_ino;
  EXPECT_EQ(st.st_size, 123);

  server->SetTargetNodeId(nodeid);
  const ssize_t expected_inval =
      static_cast<ssize_t>(sizeof(fuse_out_header) + sizeof(fuse_notify_inval_inode_out));
  ASSERT_EQ(SendNotifyInvalInode(server->fuse_fd().get(), nodeid), expected_inval)
      << strerror(errno);

  // Start GETATTR #1 on a background thread; the server holds its stale reply and sends
  // INVAL_INODE.
  std::thread stale_stat([&path] {
    struct stat stale_st = {};
    EXPECT_THAT(stat(path.c_str(), &stale_st), SyscallSucceeds());
  });
  auto join_stale_stat = fit::defer([&] {
    (void)server->ReleaseHeldGetAttr();
    stale_stat.join();
  });
  ASSERT_TRUE(server->WaitForHeldGetAttr());

  // Run GETATTR #2 to completion, caching size 456 with attr_valid = MAX.
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 456);

  // Now release the stale GETATTR #1 reply (size 123, attr_valid = MAX). It must not overwrite
  // the fresher cached attributes under GETATTR #2's MAX deadline.
  ASSERT_TRUE(server->ReleaseHeldGetAttr());
  join_stale_stat.cancel();
  stale_stat.join();

  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 456);
}

TEST_F(FuseServerTest, NotifyInvalEntryRacesWithRevalidate) {
  class InFlightRevalidateServer : public FuseServer {
   public:
    void ArmInjection() { armed_.store(true, std::memory_order_relaxed); }
    int lookup_calls() const { return lookup_calls_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleLookup(const std::shared_ptr<Node>& node,
                                          const struct fuse_in_header& in_header,
                                          const char* name) override {
      if (in_header.nodeid == FUSE_ROOT_ID && std::string_view(name) == "file") {
        lookup_calls_.fetch_add(1, std::memory_order_relaxed);
        if (armed_.load(std::memory_order_relaxed) &&
            !injected_.exchange(true, std::memory_order_relaxed)) {
          // Send INVAL_ENTRY (FUSE_EXPIRE_ONLY) while this revalidate LOOKUP is in flight, before
          // replying with entry_valid = MAX.
          const ssize_t expected = static_cast<ssize_t>(
              sizeof(fuse_out_header) + sizeof(fuse_notify_inval_entry_out) + sizeof("file"));
          if (SendNotifyInvalEntry(fuse_fd().get(), FUSE_ROOT_ID, "file", FUSE_EXPIRE_ONLY) !=
              expected) {
            const int err = errno;
            (void)WriteDataFreeResponse(in_header, -EIO);
            return testing::AssertionFailure() << "INVAL_ENTRY failed: " << strerror(err);
          }
        }
      }
      return FuseServer::HandleLookup(node, in_header, name);
    }

   private:
    std::atomic<bool> armed_{false};
    std::atomic<bool> injected_{false};
    std::atomic<int> lookup_calls_{0};
  };

  auto server = std::make_shared<InFlightRevalidateServer>();
  auto file = server->fs().AddFileAtRoot("file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

  ASSERT_TRUE(Mount(server));

  std::string path = GetMountDir() + "/file";
  struct stat st = {};
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(server->lookup_calls(), 1);

  // Expire the cached entry so the next stat triggers a revalidate LOOKUP.
  server->ArmInjection();
  const ssize_t expected_inval = static_cast<ssize_t>(
      sizeof(fuse_out_header) + sizeof(fuse_notify_inval_entry_out) + sizeof("file"));
  ASSERT_EQ(SendNotifyInvalEntry(server->fuse_fd().get(), FUSE_ROOT_ID, "file", FUSE_EXPIRE_ONLY),
            expected_inval)
      << strerror(errno);

  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(server->lookup_calls(), 2);

  // Because INVAL_ENTRY arrived while the revalidate LOOKUP was in flight, Starnix must not cache
  // its entry_valid = MAX reply and the next stat must revalidate again. Linux currently updates
  // dentry timeout unconditionally on revalidate, so allow >= 2 lookups there.
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  if (test_helper::IsStarnix()) {
    EXPECT_EQ(server->lookup_calls(), 3);
  } else {
    EXPECT_GE(server->lookup_calls(), 2);
  }
}

TEST_F(FuseServerTest, StaleGetAttrDoesNotClobberTruncate) {
  auto server = std::make_shared<HeldGetAttrServer>();
  auto file = server->fs().AddFileAtRoot("file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetSize(123);

  ASSERT_TRUE(Mount(server));

  std::string path = GetMountDir() + "/file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  struct stat st = {};
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  const uint64_t nodeid = st.st_ino;
  EXPECT_EQ(st.st_size, 123);

  server->SetTargetNodeId(nodeid);
  const ssize_t expected_inval =
      static_cast<ssize_t>(sizeof(fuse_out_header) + sizeof(fuse_notify_inval_inode_out));
  ASSERT_EQ(SendNotifyInvalInode(server->fuse_fd().get(), nodeid), expected_inval)
      << strerror(errno);

  std::thread stale_stat([&path] {
    struct stat stale_st = {};
    EXPECT_THAT(stat(path.c_str(), &stale_st), SyscallSucceeds());
  });
  auto join_stale_stat = fit::defer([&] {
    (void)server->ReleaseHeldGetAttr();
    stale_stat.join();
  });
  ASSERT_TRUE(server->WaitForHeldGetAttr());

  // Complete ftruncate while the pre-truncate GETATTR (size 123, attr_valid = MAX) is held.
  ASSERT_THAT(ftruncate(fd.get(), 456), SyscallSucceeds());

  ASSERT_TRUE(server->ReleaseHeldGetAttr());
  join_stale_stat.cancel();
  stale_stat.join();

  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 456);
}

TEST_F(FuseServerTest, StaleGetAttrDoesNotClobberChmod) {
  auto server = std::make_shared<HeldGetAttrServer>();
  auto file = server->fs().AddFileAtRoot("file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetPermissions(0644);

  ASSERT_TRUE(Mount(server));

  std::string path = GetMountDir() + "/file";
  struct stat st = {};
  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  const uint64_t nodeid = st.st_ino;
  EXPECT_EQ(st.st_mode & 0777u, 0644u);

  server->SetTargetNodeId(nodeid);
  const ssize_t expected_inval =
      static_cast<ssize_t>(sizeof(fuse_out_header) + sizeof(fuse_notify_inval_inode_out));
  ASSERT_EQ(SendNotifyInvalInode(server->fuse_fd().get(), nodeid), expected_inval)
      << strerror(errno);

  std::thread stale_stat([&path] {
    struct stat stale_st = {};
    EXPECT_THAT(stat(path.c_str(), &stale_st), SyscallSucceeds());
  });
  auto join_stale_stat = fit::defer([&] {
    (void)server->ReleaseHeldGetAttr();
    stale_stat.join();
  });
  ASSERT_TRUE(server->WaitForHeldGetAttr());

  // Complete chmod while the pre-chmod GETATTR (mode 0644, attr_valid = MAX) is held.
  ASSERT_THAT(chmod(path.c_str(), 0600), SyscallSucceeds());

  ASSERT_TRUE(server->ReleaseHeldGetAttr());
  join_stale_stat.cancel();
  stale_stat.join();

  ASSERT_THAT(stat(path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode & 0777u, 0600u);
}

TEST_F(FuseServerTest, NotifyInvalInodeRacesWithTruncate) {
  if (!test_helper::IsStarnix()) {
    // Linux's fuse_do_setattr applies SETATTR reply attributes unconditionally without checking a
    // pre-request attr_version snapshot, so it caches the stale reply even after an intervening
    // FUSE_NOTIFY_INVAL_INODE. Starnix guards SETATTR replies with attr_version.
    GTEST_SKIP() << "Linux fuse_do_setattr does not guard SETATTR replies with attr_version";
  }

  class InFlightTruncateServer : public FuseServer {
   protected:
    testing::AssertionResult HandleSetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_setattr_in* setattr_in) override {
      if ((setattr_in->valid & FATTR_SIZE) != 0 &&
          !injected_.exchange(true, std::memory_order_relaxed)) {
        node->SetSize(setattr_in->size);
        fuse_attr_out stale_attr = {};
        node->PopulateAttr(stale_attr);
        // Mutate the file out-of-band and send INVAL_INODE before replying to SETATTR.
        node->SetSize(789);
        const ssize_t expected =
            static_cast<ssize_t>(sizeof(fuse_out_header) + sizeof(fuse_notify_inval_inode_out));
        if (SendNotifyInvalInode(fuse_fd().get(), in_header.nodeid) != expected) {
          const int err = errno;
          (void)WriteDataFreeResponse(in_header, -EIO);
          return testing::AssertionFailure() << "INVAL_INODE failed: " << strerror(err);
        }
        return WriteStructResponse(in_header, stale_attr);
      }
      return FuseServer::HandleSetAttr(node, in_header, setattr_in);
    }

   private:
    std::atomic<bool> injected_{false};
  };

  auto server = std::make_shared<InFlightTruncateServer>();
  auto file = server->fs().AddFileAtRoot("file");
  file->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
  file->SetSize(123);

  ASSERT_TRUE(Mount(server));

  std::string path = GetMountDir() + "/file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  // Trigger ftruncate during which the daemon mutates the file to 789 and sends INVAL_INODE
  // before replying with size 456 and attr_valid = MAX.
  ASSERT_THAT(ftruncate(fd.get(), 456), SyscallSucceeds());

  // The stale SETATTR reply must not have cached size 456 for attr_valid = MAX.
  struct stat st = {};
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 789);
}

namespace {

// Starnix and Linux >= 6.18 keep bad FUSE inodes hashed while open descriptors remain, so path
// lookups fail with `EIO` until those descriptors close. Older Linux kernels (such as Machina's
// 6.6.13 guest) unhash bad inodes on transition, so path lookups allocate a fresh healthy inode
// while existing open descriptors still return `EIO`.
bool RequiresHashedBadInode() {
  return test_helper::IsStarnix() || test_helper::IsKernelVersionAtLeast(6, 18);
}

class MutatingGetAttrServer : public FuseServer {
 public:
  void SetNextGetAttrMode(uint32_t mode) {
    std::scoped_lock guard(mtx_);
    next_getattr_mode_ = mode;
  }

  void SetNextOpenFlags(uint32_t open_flags) {
    std::scoped_lock guard(mtx_);
    next_open_flags_ = open_flags;
  }

  void SetLseekEnosys(bool enosys) { lseek_enosys_.store(enosys, std::memory_order_relaxed); }

  uint64_t NonRootGetAttrCount() const { return getattr_count_.load(std::memory_order_relaxed); }
  uint64_t LookupCount() const { return lookup_count_.load(std::memory_order_relaxed); }
  uint64_t OpenCount() const { return open_count_.load(std::memory_order_relaxed); }
  uint64_t ReadCount() const { return read_count_.load(std::memory_order_relaxed); }
  uint64_t WriteCount() const { return write_count_.load(std::memory_order_relaxed); }
  uint64_t SetAttrCount() const { return setattr_count_.load(std::memory_order_relaxed); }
  uint64_t XAttrCount() const { return xattr_count_.load(std::memory_order_relaxed); }
  uint64_t FallocateCount() const { return fallocate_count_.load(std::memory_order_relaxed); }
  uint64_t LseekCount() const { return lseek_count_.load(std::memory_order_relaxed); }
  uint64_t PollCount() const { return poll_count_.load(std::memory_order_relaxed); }
  uint64_t LinkCount() const { return link_count_.load(std::memory_order_relaxed); }
  uint64_t ReadlinkCount() const { return readlink_count_.load(std::memory_order_relaxed); }
  uint64_t FlushCount() const { return flush_count_.load(std::memory_order_relaxed); }

 protected:
  testing::AssertionResult HandleLookup(const std::shared_ptr<Node>& dir_node,
                                        const struct fuse_in_header& in_header,
                                        const char* name) override {
    lookup_count_.fetch_add(1, std::memory_order_relaxed);
    return FuseServer::HandleLookup(dir_node, in_header, name);
  }

  testing::AssertionResult HandleOpen(const std::shared_ptr<Node>& node,
                                      const struct fuse_in_header& in_header,
                                      const struct fuse_open_in* open_in) override {
    open_count_.fetch_add(1, std::memory_order_relaxed);
    std::optional<uint32_t> open_flags;
    {
      std::scoped_lock guard(mtx_);
      open_flags = next_open_flags_;
      next_open_flags_.reset();
    }
    if (open_flags.has_value()) {
      struct fuse_open_out open_out = {
          .fh = GetNextFileHandle(),
          .open_flags = *open_flags,
      };
      return WriteStructResponse(in_header, open_out);
    }
    return FuseServer::HandleOpen(node, in_header, open_in);
  }

  testing::AssertionResult HandleFlush(const std::shared_ptr<Node>& node,
                                       const struct fuse_in_header& in_header,
                                       const struct fuse_flush_in* flush_in) override {
    flush_count_.fetch_add(1, std::memory_order_relaxed);
    return FuseServer::HandleFlush(node, in_header, flush_in);
  }

  testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_getattr_in* getattr_in) override {
    if (in_header.nodeid == FUSE_ROOT_ID) {
      return FuseServer::HandleGetAttr(node, in_header, getattr_in);
    }
    getattr_count_.fetch_add(1, std::memory_order_relaxed);
    fuse_attr_out attr_out = {};
    node->PopulateAttr(attr_out);
    {
      std::scoped_lock guard(mtx_);
      if (next_getattr_mode_.has_value()) {
        attr_out.attr.mode = *next_getattr_mode_;
        next_getattr_mode_.reset();
      }
    }
    return WriteStructResponse(in_header, attr_out);
  }

  testing::AssertionResult HandleSetAttr(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_setattr_in* setattr_in) override {
    setattr_count_.fetch_add(1, std::memory_order_relaxed);
    return FuseServer::HandleSetAttr(node, in_header, setattr_in);
  }

  testing::AssertionResult HandleXAttr(const std::shared_ptr<Node>& node,
                                       const struct fuse_in_header& in_header) override {
    xattr_count_.fetch_add(1, std::memory_order_relaxed);
    return WriteDataFreeResponse(in_header, -ENODATA);
  }

  testing::AssertionResult HandleFallocate(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_fallocate_in* fallocate_in) override {
    fallocate_count_.fetch_add(1, std::memory_order_relaxed);
    return WriteAckResponse(in_header);
  }

  testing::AssertionResult HandleLseek(const std::shared_ptr<Node>& node,
                                       const struct fuse_in_header& in_header,
                                       const struct fuse_lseek_in* lseek_in) override {
    lseek_count_.fetch_add(1, std::memory_order_relaxed);
    if (lseek_enosys_.load(std::memory_order_relaxed)) {
      return WriteDataFreeResponse(in_header, -ENOSYS);
    }
    fuse_attr_out attr_out = {};
    node->PopulateAttr(attr_out);
    if (lseek_in->offset >= attr_out.attr.size) {
      return WriteDataFreeResponse(in_header, -ENXIO);
    }
    fuse_lseek_out lseek_out = {
        .offset = lseek_in->whence == SEEK_HOLE ? attr_out.attr.size : lseek_in->offset,
    };
    return WriteStructResponse(in_header, lseek_out);
  }

  testing::AssertionResult HandlePoll(const std::shared_ptr<Node>& node,
                                      const struct fuse_in_header& in_header,
                                      const struct fuse_poll_in* poll_in) override {
    poll_count_.fetch_add(1, std::memory_order_relaxed);
    return FuseServer::HandlePoll(node, in_header, poll_in);
  }

  testing::AssertionResult HandleLink(const std::shared_ptr<Node>& dir_node,
                                      const struct fuse_in_header& in_header,
                                      const struct fuse_link_in* link_in,
                                      const char* name) override {
    link_count_.fetch_add(1, std::memory_order_relaxed);
    return FuseServer::HandleLink(dir_node, in_header, link_in, name);
  }

  testing::AssertionResult HandleReadlink(const std::shared_ptr<Node>& node,
                                          const struct fuse_in_header& in_header) override {
    readlink_count_.fetch_add(1, std::memory_order_relaxed);
    return FuseServer::HandleReadlink(node, in_header);
  }

 private:
  testing::AssertionResult HandleRead(std::shared_ptr<Node> node,
                                      const struct fuse_in_header& in_header,
                                      const struct fuse_read_in* read_in) override {
    read_count_.fetch_add(1, std::memory_order_relaxed);
    return WriteDataResponse(in_header, "hello", 5);
  }

  testing::AssertionResult HandleWrite(std::shared_ptr<Node> node,
                                       const struct fuse_in_header& in_header,
                                       const struct fuse_write_in* write_in,
                                       const void* buffer) override {
    write_count_.fetch_add(1, std::memory_order_relaxed);
    fuse_write_out write_out = {.size = write_in->size};
    return WriteStructResponse(in_header, write_out);
  }

  std::mutex mtx_;
  std::optional<uint32_t> next_getattr_mode_ __TA_GUARDED(mtx_);
  std::optional<uint32_t> next_open_flags_ __TA_GUARDED(mtx_);
  std::atomic_bool lseek_enosys_ = false;
  std::atomic_uint64_t getattr_count_ = 0;
  std::atomic_uint64_t lookup_count_ = 0;
  std::atomic_uint64_t open_count_ = 0;
  std::atomic_uint64_t read_count_ = 0;
  std::atomic_uint64_t write_count_ = 0;
  std::atomic_uint64_t setattr_count_ = 0;
  std::atomic_uint64_t xattr_count_ = 0;
  std::atomic_uint64_t fallocate_count_ = 0;
  std::atomic_uint64_t lseek_count_ = 0;
  std::atomic_uint64_t poll_count_ = 0;
  std::atomic_uint64_t link_count_ = 0;
  std::atomic_uint64_t readlink_count_ = 0;
  std::atomic_uint64_t flush_count_ = 0;
};

}  // namespace

TEST_F(FuseServerTest, GetAttrModeTypeChangeMarksInodeBad) {
  auto server = std::make_shared<MutatingGetAttrServer>();
  server->fs().RootDir()->SetAttrValidDuration(60);
  server->fs().RootDir()->SetEntryValidDuration(60);
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("file");
  file->SetPermissions(0644);
  file->SetSize(5);
  file->SetEntryValidDuration(60);
  file->SetAttrValidDuration(0);

  ASSERT_TRUE(Mount(server));

  std::string path = GetMountDir() + "/file";
  fbl::unique_fd fd(open(path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  fbl::unique_fd append_fd(open(path.c_str(), O_RDWR | O_APPEND));
  ASSERT_TRUE(append_fd.is_valid()) << strerror(errno);
  server->SetNextOpenFlags(FOPEN_DIRECT_IO);
  fbl::unique_fd direct_fd(open(path.c_str(), O_RDWR));
  ASSERT_TRUE(direct_fd.is_valid()) << strerror(errno);

  struct stat st = {};
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0644));
  uint64_t getattr_before_bad = server->NonRootGetAttrCount();
  EXPECT_GE(getattr_before_bad, 1u);

  // Returning a different S_IFMT from FUSE_GETATTR must fail with EIO and mark the inode bad.
  server->SetNextGetAttrMode(S_IFIFO | 0644);
  EXPECT_THAT(fstat(fd.get(), &st), SyscallFailsWithErrno(EIO));
  uint64_t getattr_after_bad = server->NonRootGetAttrCount();
  EXPECT_EQ(getattr_after_bad, getattr_before_bad + 1);

  // Subsequent operations on the bad inode must fail with EIO without hitting the server, even
  // though the server would now reply with S_IFREG again.
  EXPECT_THAT(fstat(fd.get(), &st), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after_bad);

  struct statx stx = {};
  EXPECT_THAT(
      syscall(SYS_statx, fd.get(), "", AT_EMPTY_PATH | AT_STATX_DONT_SYNC, STATX_BASIC_STATS, &stx),
      SyscallFailsWithErrno(EIO));

  char buf[16] = {};
  EXPECT_THAT(read(fd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->ReadCount(), 0u);
  EXPECT_THAT(write(fd.get(), "x", 1), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(write(fd.get(), "", 0), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->WriteCount(), 0u);
  EXPECT_THAT(fchmod(fd.get(), 0600), SyscallFailsWithErrno(EIO));
  // No-op setattr calls (same cached mode or unchanged owner/group) must also fail with EIO.
  EXPECT_THAT(fchmod(fd.get(), 0644), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(fchown(fd.get(), -1, -1), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(ftruncate(fd.get(), 1), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->SetAttrCount(), 0u);
  EXPECT_THAT(fsync(fd.get()), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(fdatasync(fd.get()), SyscallFailsWithErrno(EIO));
  struct termios termios = {};
  EXPECT_THAT(ioctl(fd.get(), TCGETS, &termios), SyscallFailsWithErrno(EIO));

  // Unsupported `mmap(2)` (`MAP_SHARED` with `FOPEN_DIRECT_IO` on Linux, or non-passthrough FUSE
  // on Starnix) must return `ENODEV` rather than `EIO` even when the inode is bad.
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, 4096, PROT_READ | PROT_WRITE, MAP_SHARED,
                                            direct_fd.get(), 0),
              SyscallResultIsErrno(ENODEV));

  // Extended attribute operations on a bad inode must fail with EIO without hitting the server.
  EXPECT_THAT(fgetxattr(fd.get(), "user.foo", buf, sizeof(buf)), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(fsetxattr(fd.get(), "user.foo", "bar", 3, 0), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(flistxattr(fd.get(), buf, sizeof(buf)), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(fremovexattr(fd.get(), "user.foo"), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->XAttrCount(), 0u);

  // Starnix rejects `fallocate(2)` on a bad FUSE inode with `EIO` without hitting the server,
  // consistent with `read`, `write`, `truncate`, `fsync`, and xattrs; Linux still forwards
  // `FUSE_FALLOCATE`.
  if (test_helper::IsStarnix()) {
    EXPECT_THAT(fallocate(fd.get(), 0, 0, 1), SyscallFailsWithErrno(EIO));
    EXPECT_EQ(server->FallocateCount(), 0u);
  } else {
    EXPECT_THAT(fallocate(fd.get(), 0, 0, 1), SyscallSucceeds());
    EXPECT_EQ(server->FallocateCount(), 1u);
  }
  EXPECT_EQ(server->XAttrCount(), 0u);

  // `O_APPEND` writes (both non-empty and 0-byte writes) must fail immediately with EIO without
  // issuing `FUSE_GETATTR` or `FUSE_WRITE`.
  EXPECT_THAT(write(append_fd.get(), "x", 1), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(write(append_fd.get(), "", 0), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->WriteCount(), 0u);
  EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after_bad);

  // On Linux, `poll(2)` on a bad FUSE inode still sends `FUSE_POLL`; when the server replies
  // `-ENOSYS`, Linux reports `POLLIN | POLLOUT`.
  struct pollfd pfd = {.fd = fd.get(), .events = POLLIN | POLLOUT, .revents = 0};
  ASSERT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLIN | POLLOUT);
  EXPECT_EQ(server->PollCount(), 1u);
  // On Linux, `lseek(2)` with `SEEK_SET`/`SEEK_CUR` succeeds on a bad FUSE inode, `SEEK_DATA` and
  // `SEEK_HOLE` forward `FUSE_LSEEK`, and `SEEK_END` refreshes size via `FUSE_GETATTR` (failing
  // with `EIO` only when the refreshed attributes are invalid or have a mismatched `S_IFMT`, while
  // keeping the inode bad).
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_CUR), SyscallSucceedsWithValue(0));
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_DATA), SyscallSucceedsWithValue(0));
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_HOLE), SyscallSucceedsWithValue(5));
  EXPECT_THAT(lseek(fd.get(), 5, SEEK_DATA), SyscallFailsWithErrno(ENXIO));
  EXPECT_EQ(server->LseekCount(), 3u);
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(5));
  EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after_bad + 1);
  server->SetNextGetAttrMode(S_IFIFO | 0644);
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallFailsWithErrno(EIO));
  uint64_t getattr_after_seek = server->NonRootGetAttrCount();
  EXPECT_EQ(getattr_after_seek, getattr_after_bad + 2);
  EXPECT_THAT(fstat(fd.get(), &st), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after_seek);

  // When `FUSE_LSEEK` returns `-ENOSYS`, `SEEK_DATA` and `SEEK_HOLE` fall back to refreshing
  // size via `FUSE_GETATTR`, returning offsets on a valid `S_IFREG` reply and failing with `EIO`
  // on a mismatched `S_IFIFO` reply (while keeping the inode bad).
  server->SetLseekEnosys(true);
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_DATA), SyscallSucceedsWithValue(0));
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_HOLE), SyscallSucceedsWithValue(5));
  EXPECT_EQ(server->LseekCount(), 4u);
  EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after_seek + 2);
  server->SetNextGetAttrMode(S_IFIFO | 0644);
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_DATA), SyscallFailsWithErrno(EIO));
  server->SetNextGetAttrMode(S_IFIFO | 0644);
  EXPECT_THAT(lseek(fd.get(), 0, SEEK_HOLE), SyscallFailsWithErrno(EIO));
  getattr_after_seek = server->NonRootGetAttrCount();
  EXPECT_EQ(getattr_after_seek, getattr_after_bad + 6);
  EXPECT_EQ(server->LseekCount(), 4u);
  EXPECT_THAT(fstat(fd.get(), &st), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after_seek);

  // Path-based lookup bypasses entry_valid when the cached inode is bad, and returns EIO on
  // Starnix and newer Linux kernels while an open fd pins the bad inode and the server reports
  // the same (nodeid, generation, S_IFMT). Older Linux kernels unhash the bad inode, so path
  // lookups allocate a fresh healthy inode while open descriptors continue returning EIO.
  uint64_t lookups_before_path_stat = server->LookupCount();
  int path_stat_res = fstatat(AT_FDCWD, path.c_str(), &st, AT_SYMLINK_NOFOLLOW);
  int path_stat_errno = errno;
  bool path_lookup_stayed_bad = false;
  if (RequiresHashedBadInode()) {
    EXPECT_EQ(path_stat_res, -1);
    EXPECT_EQ(path_stat_errno, EIO);
    path_lookup_stayed_bad = true;
  } else if (path_stat_res == -1) {
    EXPECT_EQ(path_stat_errno, EIO);
    path_lookup_stayed_bad = true;
  } else {
    EXPECT_EQ(path_stat_res, 0) << strerror(path_stat_errno);
    EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0644));
  }
  EXPECT_GT(server->LookupCount(), lookups_before_path_stat);
  if (path_lookup_stayed_bad) {
    EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after_seek);
    EXPECT_THAT(open(path.c_str(), O_RDONLY), SyscallFailsWithErrno(EIO));
    // `O_ACCMODE` (3) skips read/write permission checks so `open` reaches `create_file_ops`.
    EXPECT_THAT(open(path.c_str(), O_ACCMODE), SyscallFailsWithErrno(EIO));
    EXPECT_EQ(server->OpenCount(), 3u);
  } else {
    EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after_seek + 1);
    fbl::unique_fd reopened_ro(open(path.c_str(), O_RDONLY));
    EXPECT_TRUE(reopened_ro.is_valid()) << strerror(errno);
    fbl::unique_fd reopened_accmode(open(path.c_str(), O_ACCMODE));
    EXPECT_TRUE(reopened_accmode.is_valid()) << strerror(errno);
    EXPECT_EQ(server->OpenCount(), 5u);
    EXPECT_THAT(fstat(fd.get(), &st), SyscallFailsWithErrno(EIO));
  }

  // `link(2)` against a bad target inode still forwards `FUSE_LINK` when the destination
  // directory is healthy.
  std::string hardlink_path = GetMountDir() + "/bad_target_link";
  EXPECT_THAT(link(path.c_str(), hardlink_path.c_str()), SyscallSucceeds());
  EXPECT_EQ(server->LinkCount(), 1u);
  if (path_lookup_stayed_bad) {
    EXPECT_THAT(fstatat(AT_FDCWD, hardlink_path.c_str(), &st, AT_SYMLINK_NOFOLLOW),
                SyscallFailsWithErrno(EIO));
  } else {
    EXPECT_THAT(fstatat(AT_FDCWD, hardlink_path.c_str(), &st, AT_SYMLINK_NOFOLLOW),
                SyscallSucceeds());
    EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0644));
  }
  EXPECT_THAT(unlink(hardlink_path.c_str()), SyscallSucceeds());
  EXPECT_THAT(fstat(fd.get(), &st), SyscallFailsWithErrno(EIO));

  // Closing all open fds allows path lookups to evict the unreferenced bad inode and recover with
  // a healthy inode without bumping generation. Closing bad fds must not send `FUSE_FLUSH`.
  uint64_t flush_before_bad_close = server->FlushCount();
  if (path_lookup_stayed_bad) {
    EXPECT_EQ(flush_before_bad_close, 0u);
  }
  fd.reset();
  append_fd.reset();
  direct_fd.reset();
  EXPECT_EQ(server->FlushCount(), flush_before_bad_close);
  ASSERT_THAT(fstatat(AT_FDCWD, path.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0644));
  fbl::unique_fd recovered_fd(open(path.c_str(), O_RDONLY));
  ASSERT_TRUE(recovered_fd.is_valid()) << strerror(errno);

  // Re-poisoning the recovered healthy inode via `lseek(SEEK_END)` marks it bad so a follow-up
  // `fstat` fails with `EIO` without issuing another `FUSE_GETATTR`; bumping generation then
  // replaces the cached entry with a fresh healthy node while `recovered_fd` remains bad.
  server->SetNextGetAttrMode(S_IFIFO | 0644);
  uint64_t getattr_before_recovered_seek = server->NonRootGetAttrCount();
  EXPECT_THAT(lseek(recovered_fd.get(), 0, SEEK_END), SyscallFailsWithErrno(EIO));
  uint64_t getattr_after_recovered_seek = server->NonRootGetAttrCount();
  EXPECT_EQ(getattr_after_recovered_seek, getattr_before_recovered_seek + 1);
  EXPECT_THAT(fstat(recovered_fd.get(), &st), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after_recovered_seek);
  file->IncrementGeneration();
  ASSERT_THAT(fstatat(AT_FDCWD, path.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0644));
  EXPECT_THAT(fstat(recovered_fd.get(), &st), SyscallFailsWithErrno(EIO));
  recovered_fd.reset();
  EXPECT_EQ(server->FlushCount(), flush_before_bad_close);
}

TEST_F(FuseServerTest, BadSymlinkReadlinkReturnsEio) {
  auto server = std::make_shared<MutatingGetAttrServer>();
  server->fs().RootDir()->SetAttrValidDuration(60);
  server->fs().RootDir()->SetEntryValidDuration(60);
  constexpr std::string_view kTarget = "target_path";
  std::shared_ptr<Symlink> sym = server->fs().AddSymlinkAtRoot("sym", std::string(kTarget));
  sym->SetPermissions(0777);
  sym->SetEntryValidDuration(60);
  sym->SetAttrValidDuration(0);

  ASSERT_TRUE(Mount(server));

  // Bad symlink `readlinkat(sym_fd, ...)` must fail with EIO without sending `FUSE_READLINK`.
  // Path-based `readlink` also returns EIO when bad inodes remain hashed.
  std::string sym_path = GetMountDir() + "/sym";
  fbl::unique_fd sym_fd(open(sym_path.c_str(), O_PATH | O_NOFOLLOW));
  ASSERT_TRUE(sym_fd.is_valid()) << strerror(errno);
  struct stat st = {};
  ASSERT_THAT(lstat(sym_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, static_cast<off_t>(kTarget.size()));
  server->SetNextGetAttrMode(S_IFREG | 0644);
  EXPECT_THAT(fstat(sym_fd.get(), &st), SyscallFailsWithErrno(EIO));
  char buf[32] = {};
  ssize_t path_readlink_len = readlink(sym_path.c_str(), buf, sizeof(buf));
  int path_readlink_errno = errno;
  if (RequiresHashedBadInode()) {
    EXPECT_EQ(path_readlink_len, -1);
    EXPECT_EQ(path_readlink_errno, EIO);
    EXPECT_EQ(server->ReadlinkCount(), 0u);
  } else if (path_readlink_len == -1) {
    EXPECT_EQ(path_readlink_errno, EIO);
    EXPECT_EQ(server->ReadlinkCount(), 0u);
  } else {
    EXPECT_EQ(path_readlink_len, static_cast<ssize_t>(kTarget.size()));
    EXPECT_EQ(std::string_view(buf, static_cast<size_t>(path_readlink_len)), kTarget);
    EXPECT_EQ(server->ReadlinkCount(), 1u);
  }
  uint64_t readlinks_before_fd = server->ReadlinkCount();
  EXPECT_THAT(readlinkat(sym_fd.get(), "", buf, sizeof(buf)), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->ReadlinkCount(), readlinks_before_fd);
}

TEST_F(FuseServerTest, GetAttrSizeOverflowMarksInodeBad) {
  class SizeOverflowGetAttrServer : public FuseServer {
   public:
    void TriggerSizeOverflow() { overflow_next_.store(true, std::memory_order_relaxed); }
    uint64_t NonRootGetAttrCount() const { return getattr_count_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_getattr_in* getattr_in) override {
      if (in_header.nodeid == FUSE_ROOT_ID) {
        return FuseServer::HandleGetAttr(node, in_header, getattr_in);
      }
      getattr_count_.fetch_add(1, std::memory_order_relaxed);
      fuse_attr_out attr_out = {};
      node->PopulateAttr(attr_out);
      if (overflow_next_.exchange(false, std::memory_order_relaxed)) {
        attr_out.attr.size = static_cast<uint64_t>(std::numeric_limits<int64_t>::max()) + 1;
      }
      return WriteStructResponse(in_header, attr_out);
    }

   private:
    std::atomic_bool overflow_next_ = false;
    std::atomic_uint64_t getattr_count_ = 0;
  };

  auto server = std::make_shared<SizeOverflowGetAttrServer>();
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("file");
  file->SetSize(5);
  file->SetEntryValidDuration(60);
  file->SetAttrValidDuration(0);

  ASSERT_TRUE(Mount(server));

  fbl::unique_fd fd(open((GetMountDir() + "/file").c_str(), O_RDONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  struct stat st = {};
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_size, 5);
  uint64_t getattr_before = server->NonRootGetAttrCount();

  server->TriggerSizeOverflow();
  EXPECT_THAT(fstat(fd.get(), &st), SyscallFailsWithErrno(EIO));
  uint64_t getattr_after = server->NonRootGetAttrCount();
  EXPECT_EQ(getattr_after, getattr_before + 1);

  EXPECT_THAT(fstat(fd.get(), &st), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->NonRootGetAttrCount(), getattr_after);

  struct statx stx = {};
  EXPECT_THAT(
      syscall(SYS_statx, fd.get(), "", AT_EMPTY_PATH | AT_STATX_DONT_SYNC, STATX_BASIC_STATS, &stx),
      SyscallFailsWithErrno(EIO));
}

TEST_F(FuseServerTest, SetAttrModeTypeChangeMarksInodeBad) {
  class BadSetAttrServer : public FuseServer {
   public:
    uint64_t SetAttrCount() const { return setattr_count_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleSetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_setattr_in* setattr_in) override {
      setattr_count_.fetch_add(1, std::memory_order_relaxed);
      fuse_attr_out attr_out = {};
      node->PopulateAttr(attr_out);
      if ((setattr_in->valid & FATTR_SIZE) != 0) {
        attr_out.attr.size = setattr_in->size;
      }
      attr_out.attr.mode = S_IFIFO | 0600;
      return WriteStructResponse(in_header, attr_out);
    }

   private:
    std::atomic_uint64_t setattr_count_ = 0;
  };

  auto server = std::make_shared<BadSetAttrServer>();
  std::shared_ptr<File> chmod_file = server->fs().AddFileAtRoot("chmod_file");
  chmod_file->SetPermissions(0644);
  chmod_file->SetEntryValidDuration(60);
  chmod_file->SetAttrValidDuration(60);

  std::shared_ptr<File> trunc_file = server->fs().AddFileAtRoot("trunc_file");
  trunc_file->SetPermissions(0644);
  trunc_file->SetSize(20);
  trunc_file->SetEntryValidDuration(60);
  trunc_file->SetAttrValidDuration(60);

  ASSERT_TRUE(Mount(server));

  fbl::unique_fd chmod_fd(open((GetMountDir() + "/chmod_file").c_str(), O_RDWR));
  ASSERT_TRUE(chmod_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(fchmod(chmod_fd.get(), 0600), SyscallFailsWithErrno(EIO));
  struct stat st = {};
  EXPECT_THAT(fstat(chmod_fd.get(), &st), SyscallFailsWithErrno(EIO));

  fbl::unique_fd trunc_fd(open((GetMountDir() + "/trunc_file").c_str(), O_RDWR));
  ASSERT_TRUE(trunc_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(ftruncate(trunc_fd.get(), 10), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(fstat(trunc_fd.get(), &st), SyscallFailsWithErrno(EIO));
  uint64_t setattr_after_trunc = server->SetAttrCount();
  EXPECT_EQ(setattr_after_trunc, 2u);
  // Cached size must remain untouched, and a follow-up `ftruncate` (after `HAS_NO_PRIVILEGES` was
  // already cached by the first `ftruncate`) must fail with `EIO` without sending `FUSE_SETATTR`.
  EXPECT_THAT(lseek(trunc_fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(20));
  EXPECT_THAT(ftruncate(trunc_fd.get(), 10), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->SetAttrCount(), setattr_after_trunc);
}

TEST_F(FuseServerTest, LookupAndRevalidateModeTypeChangeReplaceInode) {
  class TypeChangingLookupServer : public FuseServer {
   public:
    void SetOverrideMode(const std::string& name, uint32_t mode) {
      std::scoped_lock guard(mtx_);
      override_modes_[name] = mode;
    }

   protected:
    testing::AssertionResult HandleLookup(const std::shared_ptr<Node>& dir_node,
                                          const struct fuse_in_header& in_header,
                                          const char* name) override {
      fuse_entry_out entry_out = {};
      if (!HandleLookupInner(dir_node, in_header, name, entry_out)) {
        return testing::AssertionSuccess();
      }
      {
        std::scoped_lock guard(mtx_);
        auto it = override_modes_.find(name);
        if (it != override_modes_.end()) {
          entry_out.attr.mode = it->second;
        }
      }
      return WriteStructResponse(in_header, entry_out);
    }

   private:
    std::mutex mtx_;
    std::unordered_map<std::string, uint32_t> override_modes_ __TA_GUARDED(mtx_);
  };

  auto server = std::make_shared<TypeChangingLookupServer>();
  server->fs().RootDir()->SetEntryValidDuration(60);
  server->fs().RootDir()->SetAttrValidDuration(60);

  // Hardlink case: two names share the same nodeid and generation, but the second lookup reports
  // a different S_IFMT.
  std::shared_ptr<File> link_file = server->fs().AddFileAtRoot("link1");
  link_file->SetPermissions(0644);
  link_file->SetEntryValidDuration(60);
  link_file->SetAttrValidDuration(60);
  server->fs().RootDir()->AddChild("link2", link_file);

  // Revalidate case: entry_valid == 0 forces dentry revalidation on the second path walk.
  std::shared_ptr<File> reval_file = server->fs().AddFileAtRoot("reval");
  reval_file->SetPermissions(0644);
  reval_file->SetEntryValidDuration(0);
  reval_file->SetAttrValidDuration(60);

  // Generation-change case: bumping generation while keeping S_IFMT unchanged must replace the
  // inode and mark the previously open inode bad on lookup/revalidation.
  std::shared_ptr<File> gen_file = server->fs().AddFileAtRoot("gen_reval");
  gen_file->SetPermissions(0644);
  gen_file->SetEntryValidDuration(0);
  gen_file->SetAttrValidDuration(60);

  ASSERT_TRUE(Mount(server));

  fbl::unique_fd link1_fd(open((GetMountDir() + "/link1").c_str(), O_RDONLY));
  ASSERT_TRUE(link1_fd.is_valid()) << strerror(errno);

  server->SetOverrideMode("link2", S_IFIFO | 0644);
  struct stat st = {};
  ASSERT_THAT(fstatat(AT_FDCWD, (GetMountDir() + "/link2").c_str(), &st, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFIFO | 0644));
  EXPECT_THAT(fstat(link1_fd.get(), &st), SyscallFailsWithErrno(EIO));

  fbl::unique_fd reval_fd(open((GetMountDir() + "/reval").c_str(), O_RDONLY));
  ASSERT_TRUE(reval_fd.is_valid()) << strerror(errno);

  server->SetOverrideMode("reval", S_IFDIR | 0755);
  ASSERT_THAT(fstatat(AT_FDCWD, (GetMountDir() + "/reval").c_str(), &st, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFDIR | 0755));
  EXPECT_THAT(fstat(reval_fd.get(), &st), SyscallFailsWithErrno(EIO));

  fbl::unique_fd gen_fd(open((GetMountDir() + "/gen_reval").c_str(), O_RDONLY));
  ASSERT_TRUE(gen_fd.is_valid()) << strerror(errno);
  ASSERT_THAT(fstat(gen_fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0644));

  gen_file->IncrementGeneration();
  gen_file->SetPermissions(0600);
  ASSERT_THAT(fstatat(AT_FDCWD, (GetMountDir() + "/gen_reval").c_str(), &st, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0600));
  EXPECT_THAT(fstat(gen_fd.get(), &st), SyscallFailsWithErrno(EIO));
}

TEST_F(FuseServerTest, BadDirectoryOperationsReturnEio) {
  class MutatingDirGetAttrServer : public MutatingGetAttrServer {
   public:
    uint64_t MkdirCount() const { return mkdir_count_.load(std::memory_order_relaxed); }
    uint64_t UnlinkCount() const { return unlink_count_.load(std::memory_order_relaxed); }
    uint64_t RenameCount() const { return rename_count_.load(std::memory_order_relaxed); }
    uint64_t ReaddirCount() const { return readdir_count_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleMkdir(const std::shared_ptr<Node>& dir_node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_mkdir_in* mkdir_in,
                                         const char* name) override {
      mkdir_count_.fetch_add(1, std::memory_order_relaxed);
      return MutatingGetAttrServer::HandleMkdir(dir_node, in_header, mkdir_in, name);
    }

    testing::AssertionResult HandleUnlink(const std::shared_ptr<Node>& dir_node,
                                          const struct fuse_in_header& in_header,
                                          const char* name) override {
      unlink_count_.fetch_add(1, std::memory_order_relaxed);
      return MutatingGetAttrServer::HandleUnlink(dir_node, in_header, name);
    }

    testing::AssertionResult HandleRename(const std::shared_ptr<Node>& source_dir_node,
                                          const struct fuse_in_header& in_header,
                                          const struct fuse_rename2_in* rename_in, const char* name,
                                          const char* target_name) override {
      rename_count_.fetch_add(1, std::memory_order_relaxed);
      return MutatingGetAttrServer::HandleRename(source_dir_node, in_header, rename_in, name,
                                                 target_name);
    }

    testing::AssertionResult HandleReaddir(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_read_in* read_in) override {
      readdir_count_.fetch_add(1, std::memory_order_relaxed);
      return MutatingGetAttrServer::HandleReaddir(node, in_header, read_in);
    }

   private:
    std::atomic_uint64_t mkdir_count_ = 0;
    std::atomic_uint64_t unlink_count_ = 0;
    std::atomic_uint64_t rename_count_ = 0;
    std::atomic_uint64_t readdir_count_ = 0;
  };

  auto server = std::make_shared<MutatingDirGetAttrServer>();
  server->fs().RootDir()->SetEntryValidDuration(60);
  server->fs().RootDir()->SetAttrValidDuration(60);
  std::shared_ptr<Directory> dir = server->fs().AddDirAtRoot("dir");
  dir->SetPermissions(0755);
  dir->SetEntryValidDuration(60);
  dir->SetAttrValidDuration(0);
  std::shared_ptr<File> child = server->fs().AddFileAt(dir, "child");
  child->SetPermissions(0644);
  child->SetEntryValidDuration(60);
  child->SetAttrValidDuration(60);
  std::shared_ptr<File> root_file = server->fs().AddFileAtRoot("root_file");
  root_file->SetPermissions(0644);
  root_file->SetEntryValidDuration(60);
  root_file->SetAttrValidDuration(60);

  ASSERT_TRUE(Mount(server));

  fbl::unique_fd root_fd(open(GetMountDir().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(root_fd.is_valid()) << strerror(errno);
  fbl::unique_fd dir_fd(open((GetMountDir() + "/dir").c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(dir_fd.is_valid()) << strerror(errno);

  // Cache `child` and `root_file` before marking `dir` bad so subsequent mutating directory
  // operations exercise the bad-directory checks rather than lookup-only paths.
  struct stat st = {};
  ASSERT_THAT(fstatat(dir_fd.get(), "child", &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
  ASSERT_THAT(fstatat(root_fd.get(), "root_file", &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
  ASSERT_THAT(fstat(dir_fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFDIR | 0755));

  server->SetNextGetAttrMode(S_IFREG | 0644);
  EXPECT_THAT(fstat(dir_fd.get(), &st), SyscallFailsWithErrno(EIO));

  char read_buf[16];
  EXPECT_THAT(read(dir_fd.get(), read_buf, sizeof(read_buf)), SyscallFailsWithErrno(EISDIR));

  struct pollfd pfd = {.fd = dir_fd.get(), .events = POLLIN | POLLOUT, .revents = 0};
  ASSERT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(1));
  EXPECT_EQ(pfd.revents, POLLIN | POLLOUT);
  EXPECT_EQ(server->PollCount(), 0u);

  char dirent_buf[4096];
  EXPECT_THAT(syscall(SYS_getdents64, dir_fd.get(), dirent_buf, sizeof(dirent_buf)),
              SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->ReaddirCount(), 0u);
  struct termios termios = {};
  EXPECT_THAT(ioctl(dir_fd.get(), TCGETS, &termios), SyscallFailsWithErrno(EIO));

  // Mutating operations on a bad directory (including rename with bad `new_parent`) must fail with
  // EIO without sending requests to the daemon.
  EXPECT_THAT(mkdirat(dir_fd.get(), "sub", 0755), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(unlinkat(dir_fd.get(), "child", 0), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(renameat(root_fd.get(), "root_file", dir_fd.get(), "moved"),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(renameat(dir_fd.get(), "child", root_fd.get(), "moved_out"),
              SyscallFailsWithErrno(EIO));
  EXPECT_THAT(linkat(root_fd.get(), "root_file", dir_fd.get(), "linked", 0),
              SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->MkdirCount(), 0u);
  EXPECT_EQ(server->UnlinkCount(), 0u);
  EXPECT_EQ(server->RenameCount(), 0u);
  EXPECT_EQ(server->LinkCount(), 0u);

  // A path lookup touching the bad directory revalidates and evicts its cached directory entry and
  // cached child `dir/child`, but must not mark the open directory dead (which would turn
  // subsequent `getdents64` into `ENOENT` instead of `EIO`).
  std::string dir_path = GetMountDir() + "/dir";
  int dir_stat_res = fstatat(AT_FDCWD, dir_path.c_str(), &st, AT_SYMLINK_NOFOLLOW);
  int dir_stat_errno = errno;
  if (RequiresHashedBadInode()) {
    EXPECT_EQ(dir_stat_res, -1);
    EXPECT_EQ(dir_stat_errno, EIO);
  } else if (dir_stat_res == -1) {
    EXPECT_EQ(dir_stat_errno, EIO);
  } else {
    EXPECT_EQ(dir_stat_res, 0) << strerror(dir_stat_errno);
    EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFDIR | 0755));
  }
  EXPECT_THAT(syscall(SYS_getdents64, dir_fd.get(), dirent_buf, sizeof(dirent_buf)),
              SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->ReaddirCount(), 0u);

  // Closing `dir_fd` drops the last reference to the bad directory inode (`dir/child` was already
  // evicted during the earlier revalidation), so subsequent lookups recover cleanly.
  dir_fd.reset();
  ASSERT_THAT(fstatat(AT_FDCWD, dir_path.c_str(), &st, AT_SYMLINK_NOFOLLOW), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFDIR | 0755));
  fbl::unique_fd recovered_dir_fd(open(dir_path.c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(recovered_dir_fd.is_valid()) << strerror(errno);
  EXPECT_THAT(syscall(SYS_getdents64, recovered_dir_fd.get(), dirent_buf, sizeof(dirent_buf)),
              SyscallSucceeds());
  ASSERT_THAT(fstatat(recovered_dir_fd.get(), "child", &st, AT_SYMLINK_NOFOLLOW),
              SyscallSucceeds());
}

TEST_F(FuseServerTest, BadRootInodeStillAllowsFstatfs) {
  class BadRootGetAttrServer : public FuseServer {
   public:
    void MutateNextRootGetAttr() { mutate_root_.store(true, std::memory_order_relaxed); }
    uint64_t RootGetAttrCount() const {
      return root_getattr_count_.load(std::memory_order_relaxed);
    }
    uint64_t StatfsCount() const { return statfs_count_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_getattr_in* getattr_in) override {
      if (in_header.nodeid == FUSE_ROOT_ID) {
        root_getattr_count_.fetch_add(1, std::memory_order_relaxed);
        fuse_attr_out attr_out = {};
        node->PopulateAttr(attr_out);
        if (mutate_root_.exchange(false, std::memory_order_relaxed)) {
          attr_out.attr.mode = S_IFREG | 0644;
        }
        return WriteStructResponse(in_header, attr_out);
      }
      return FuseServer::HandleGetAttr(node, in_header, getattr_in);
    }

    testing::AssertionResult HandleStatfs(const std::shared_ptr<Node>& node,
                                          const struct fuse_in_header& in_header) override {
      statfs_count_.fetch_add(1, std::memory_order_relaxed);
      return FuseServer::HandleStatfs(node, in_header);
    }

   private:
    std::atomic_bool mutate_root_ = false;
    std::atomic_uint64_t root_getattr_count_ = 0;
    std::atomic_uint64_t statfs_count_ = 0;
  };

  auto server = std::make_shared<BadRootGetAttrServer>();
  server->fs().RootDir()->SetPermissions(0755);
  server->fs().RootDir()->SetAttrValidDuration(0);
  server->fs().RootDir()->SetEntryValidDuration(60);
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("file");
  file->SetPermissions(0644);
  file->SetEntryValidDuration(60);
  file->SetAttrValidDuration(60);

  ASSERT_TRUE(Mount(server));

  fbl::unique_fd root_fd(open(GetMountDir().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(root_fd.is_valid()) << strerror(errno);
  fbl::unique_fd file_fd(open((GetMountDir() + "/file").c_str(), O_RDONLY));
  ASSERT_TRUE(file_fd.is_valid()) << strerror(errno);

  struct stat st = {};
  server->MutateNextRootGetAttr();
  EXPECT_THAT(fstat(root_fd.get(), &st), SyscallFailsWithErrno(EIO));
  uint64_t getattr_after_bad = server->RootGetAttrCount();
  EXPECT_THAT(fstat(root_fd.get(), &st), SyscallFailsWithErrno(EIO));
  EXPECT_EQ(server->RootGetAttrCount(), getattr_after_bad);

  struct statfs sfs = {};
  ASSERT_THAT(fstatfs(root_fd.get(), &sfs), SyscallSucceeds());
  EXPECT_EQ(static_cast<uint64_t>(sfs.f_type), static_cast<uint64_t>(FUSE_SUPER_MAGIC));
  EXPECT_EQ(sfs.f_bsize, 4096);
  ASSERT_THAT(fstatfs(file_fd.get(), &sfs), SyscallSucceeds());
  EXPECT_EQ(static_cast<uint64_t>(sfs.f_type), static_cast<uint64_t>(FUSE_SUPER_MAGIC));
  EXPECT_EQ(server->StatfsCount(), 2u);
}

TEST_F(FuseServerTest, InvalidLinkReplyDoesNotPoisonTarget) {
  class BadLinkReplyServer : public FuseServer {
   public:
    void SetReplyMode(uint32_t mode) { reply_mode_.store(mode, std::memory_order_relaxed); }
    void SetReplySize(uint64_t size) { reply_size_.store(size, std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleLink(const std::shared_ptr<Node>& dir_node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_link_in* link_in,
                                        const char* name) override {
      auto target_node = fs().Lookup(link_in->oldnodeid);
      if (!target_node) {
        return WriteDataFreeResponse(in_header, -ENOENT);
      }
      fuse_entry_out entry_out = {};
      target_node->PopulateEntry(entry_out);
      entry_out.attr.mode = reply_mode_.load(std::memory_order_relaxed);
      entry_out.attr.size = reply_size_.load(std::memory_order_relaxed);
      return WriteStructResponse(in_header, entry_out);
    }

   private:
    std::atomic_uint32_t reply_mode_ = static_cast<uint32_t>(S_IFIFO) | 0644u;
    std::atomic_uint64_t reply_size_ = 5;
  };

  auto server = std::make_shared<BadLinkReplyServer>();
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("target");
  file->SetPermissions(0644);
  file->SetSize(5);
  file->SetEntryValidDuration(60);
  file->SetAttrValidDuration(0);

  ASSERT_TRUE(Mount(server));

  std::string target_path = GetMountDir() + "/target";
  fbl::unique_fd fd(open(target_path.c_str(), O_RDWR));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);

  struct stat st = {};
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0644));

  // Mismatched S_IFMT in FUSE_LINK reply must fail with EIO without marking the target inode bad.
  server->SetReplyMode(static_cast<uint32_t>(S_IFIFO) | 0644u);
  server->SetReplySize(5);
  EXPECT_THAT(link(target_path.c_str(), (GetMountDir() + "/bad_type_link").c_str()),
              SyscallFailsWithErrno(EIO));
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0644));

  // Invalid size (> INT64_MAX) in FUSE_LINK reply must also fail with EIO without poisoning target.
  server->SetReplyMode(static_cast<uint32_t>(S_IFREG) | 0644u);
  server->SetReplySize(static_cast<uint64_t>(std::numeric_limits<int64_t>::max()) + 1);
  EXPECT_THAT(link(target_path.c_str(), (GetMountDir() + "/bad_size_link").c_str()),
              SyscallFailsWithErrno(EIO));
  ASSERT_THAT(fstat(fd.get(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_mode, static_cast<mode_t>(S_IFREG | 0644));
}

TEST_F(FuseServerTest, PassthroughBadInode) {
  class PassthroughBadInodeServer : public PassthroughMmapServer {
   public:
    void SetNextGetAttrMode(uint32_t mode) {
      std::scoped_lock guard(attr_mtx_);
      next_getattr_mode_ = mode;
    }

   protected:
    testing::AssertionResult HandleGetAttr(const std::shared_ptr<Node>& node,
                                           const struct fuse_in_header& in_header,
                                           const struct fuse_getattr_in* getattr_in) override {
      if (in_header.nodeid != FUSE_ROOT_ID) {
        std::optional<uint32_t> override_mode;
        {
          std::scoped_lock guard(attr_mtx_);
          override_mode = next_getattr_mode_;
          next_getattr_mode_.reset();
        }
        if (override_mode.has_value()) {
          fuse_attr_out attr_out = {};
          node->PopulateAttr(attr_out);
          attr_out.attr.mode = *override_mode;
          return WriteStructResponse(in_header, attr_out);
        }
      }
      return PassthroughMmapServer::HandleGetAttr(node, in_header, getattr_in);
    }

   private:
    std::mutex attr_mtx_;
    std::optional<uint32_t> next_getattr_mode_ __TA_GUARDED(attr_mtx_);
  };

  auto server = std::make_shared<PassthroughBadInodeServer>();
  std::shared_ptr<File> pt_file = server->fs().AddFileAtRoot("passthrough_file");
  ASSERT_TRUE(pt_file);
  pt_file->SetSize(4096);
  pt_file->SetPermissions(0666);
  pt_file->SetAttrValidDuration(0);

  ASSERT_TRUE(Mount(server));
  server->WaitForInit();
  if (!server->kernel_supports_passthrough()) {
    ASSERT_FALSE(test_helper::IsStarnix());
    GTEST_SKIP() << "FUSE passthrough is not supported by the kernel";
  }

  test_helper::ScopedTempFD backing_fd;
  ASSERT_TRUE(backing_fd.is_valid());

  ASSERT_THAT(ftruncate(backing_fd.fd(), 4096), SyscallSucceeds());
  const char test_data[] = "FUSE Passthrough Bad Inode Data";
  ASSERT_THAT(pwrite(backing_fd.fd(), test_data, sizeof(test_data), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(test_data))));

  int backing_fd_raw = backing_fd.fd();
  int passthrough_id =
      ioctl(server->fuse_fd().get(), FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2, &backing_fd_raw);
  ASSERT_THAT(passthrough_id, SyscallSucceedsWithValue(testing::Gt(0)));
  server->SetPassthrough(pt_file, static_cast<uint32_t>(passthrough_id));

  std::string pt_path = GetMountDir() + "/passthrough_file";
  fbl::unique_fd pt_client_fd(open(pt_path.c_str(), O_RDWR));
  ASSERT_TRUE(pt_client_fd.is_valid()) << strerror(errno);

  // Sanity-check healthy passthrough read and write before marking the inode bad. The healthy
  // write also caches `HAS_NO_PRIVILEGES`, ensuring the post-bad `write` below reaches
  // `FuseFileObject::write`'s `is_bad` guard rather than failing earlier in privilege clearing.
  char read_buf[64] = {};
  ASSERT_THAT(pread(pt_client_fd.get(), read_buf, sizeof(test_data), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(test_data))));
  EXPECT_STREQ(read_buf, test_data);
  ASSERT_THAT(pwrite(pt_client_fd.get(), test_data, sizeof(test_data), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(test_data))));

  // Mark the passthrough inode bad via a mismatched S_IFMT in FUSE_GETATTR.
  struct stat st = {};
  server->SetNextGetAttrMode(S_IFIFO | 0666);
  EXPECT_THAT(fstat(pt_client_fd.get(), &st), SyscallFailsWithErrno(EIO));

  // Once marked bad, passthrough read, write, fsync, and fdatasync must fail with EIO without
  // delegating to the backing file.
  EXPECT_THAT(read(pt_client_fd.get(), read_buf, sizeof(read_buf)), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(write(pt_client_fd.get(), "X", 1), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(fsync(pt_client_fd.get()), SyscallFailsWithErrno(EIO));
  EXPECT_THAT(fdatasync(pt_client_fd.get()), SyscallFailsWithErrno(EIO));

  memset(read_buf, 0, sizeof(read_buf));
  ASSERT_THAT(pread(backing_fd.fd(), read_buf, sizeof(test_data), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(test_data))));
  EXPECT_STREQ(read_buf, test_data);

  // `mmap(2)` on a bad passthrough FUSE inode still delegates to the backing file.
  auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, pt_client_fd.get(), 0));
  EXPECT_STREQ(mapping.as<const char>(), test_data);

  const char modified_data[] = "Modified Bad Passthrough Mmap!";
  memcpy(mapping.mapping(), modified_data, sizeof(modified_data));
  ASSERT_THAT(msync(mapping.mapping(), 4096, MS_SYNC), SyscallSucceeds());
  mapping.Unmap();

  memset(read_buf, 0, sizeof(read_buf));
  ASSERT_THAT(pread(backing_fd.fd(), read_buf, sizeof(modified_data), 0),
              SyscallSucceedsWithValue(static_cast<ssize_t>(sizeof(modified_data))));
  EXPECT_STREQ(read_buf, modified_data);
}

TEST_F(FuseServerTest, WriteEnforcesOSyncAndODSync) {
  class SyncTrackingServer : public FuseServer {
   public:
    void SetFsyncError(int err) { fsync_error_.store(err, std::memory_order_relaxed); }

    std::vector<uint32_t> TakeFsyncFlags() {
      std::lock_guard guard(fsync_mtx_);
      std::vector<uint32_t> result;
      result.swap(fsync_flags_);
      return result;
    }

   protected:
    testing::AssertionResult HandleRead(std::shared_ptr<Node> node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_read_in* read_in) override {
      std::string data(read_in->size, 'a');
      return WriteDataResponse(in_header, data.data(), data.size());
    }

    testing::AssertionResult HandleWrite(std::shared_ptr<Node> node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_write_in* write_in,
                                         const void* buffer) override {
      max_size_ = std::max(max_size_, static_cast<size_t>(write_in->offset) + write_in->size);
      node->SetSize(max_size_);

      fuse_write_out write_out = {
          .size = write_in->size,
      };
      return WriteStructResponse(in_header, write_out);
    }

    testing::AssertionResult HandleFsync(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_fsync_in* fsync_in) override {
      {
        std::lock_guard guard(fsync_mtx_);
        fsync_flags_.push_back(fsync_in->fsync_flags);
      }
      int err = fsync_error_.load(std::memory_order_relaxed);
      return WriteDataFreeResponse(in_header, err == 0 ? 0 : -err);
    }

   private:
    size_t max_size_ = 0;
    std::mutex fsync_mtx_;
    std::vector<uint32_t> fsync_flags_;
    std::atomic_int fsync_error_ = 0;
  };

  auto server = std::make_shared<SyncTrackingServer>();
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("sync_file");
  ASSERT_TRUE(file);
  file->SetPermissions(0666);

  constexpr char kPayload[] = "hello";
  constexpr size_t kPayloadLen = sizeof(kPayload) - 1;
  std::shared_ptr<File> copy_src_file = server->fs().AddFileAtRoot("copy_src");
  ASSERT_TRUE(copy_src_file);
  copy_src_file->SetPermissions(0666);
  copy_src_file->SetSize(kPayloadLen);

  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  const std::string path = GetMountDir() + "/sync_file";
  const std::string copy_src_path = GetMountDir() + "/copy_src";

  // O_SYNC sends FUSE_FSYNC with fsync_flags == 0 for write, pwrite, writev, and skips 0-byte
  // writes.
  {
    fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_SYNC));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    EXPECT_EQ(write(fd.get(), kPayload, 0), 0);
    EXPECT_THAT(server->TakeFsyncFlags(), testing::IsEmpty());

    EXPECT_EQ(write(fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));

    EXPECT_EQ(pwrite(fd.get(), kPayload, kPayloadLen, 0), static_cast<ssize_t>(kPayloadLen));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));

    struct iovec iov[] = {
        {.iov_base = const_cast<char*>("ab"), .iov_len = 2},
        {.iov_base = const_cast<char*>("cd"), .iov_len = 2},
    };
    EXPECT_EQ(writev(fd.get(), iov, std::size(iov)), 4);
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
  }

  // O_DSYNC sends FUSE_FSYNC with FUSE_FSYNC_FDATASYNC for write, pwrite, writev, and skips
  // 0-byte writes.
  {
    fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_DSYNC));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    EXPECT_EQ(write(fd.get(), kPayload, 0), 0);
    EXPECT_THAT(server->TakeFsyncFlags(), testing::IsEmpty());

    EXPECT_EQ(write(fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(FUSE_FSYNC_FDATASYNC));

    EXPECT_EQ(pwrite(fd.get(), kPayload, kPayloadLen, 0), static_cast<ssize_t>(kPayloadLen));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(FUSE_FSYNC_FDATASYNC));

    struct iovec iov[] = {
        {.iov_base = const_cast<char*>("ef"), .iov_len = 2},
        {.iov_base = const_cast<char*>("gh"), .iov_len = 2},
    };
    EXPECT_EQ(writev(fd.get(), iov, std::size(iov)), 4);
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(FUSE_FSYNC_FDATASYNC));
  }

  // Bare __O_SYNC (without O_DSYNC) is normalized to full O_SYNC.
  {
    constexpr int kBareOSync = O_SYNC & ~O_DSYNC;
    ASSERT_NE(kBareOSync, 0);
    fbl::unique_fd fd(open(path.c_str(), O_RDWR | kBareOSync));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    int fl = fcntl(fd.get(), F_GETFL);
    ASSERT_NE(fl, -1) << strerror(errno);
    EXPECT_EQ(fl & O_SYNC, O_SYNC);

    EXPECT_EQ(write(fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
  }

  // Plain writes without O_SYNC or O_DSYNC do not send FUSE_FSYNC.
  {
    fbl::unique_fd fd(open(path.c_str(), O_RDWR));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    EXPECT_EQ(write(fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::IsEmpty());
  }

  // Multi-page sendfile to an O_SYNC file sends a single FUSE_FSYNC at the end rather than one
  // per page.
  {
    const size_t page_size = static_cast<size_t>(sysconf(_SC_PAGE_SIZE));
    const size_t copy_size = page_size * 2;
    test_helper::ScopedTempFD src_file;
    ASSERT_TRUE(src_file);
    std::vector<char> src_data(copy_size, 'x');
    ASSERT_EQ(write(src_file.fd(), src_data.data(), src_data.size()),
              static_cast<ssize_t>(src_data.size()));
    ASSERT_EQ(lseek(src_file.fd(), 0, SEEK_SET), 0);

    fbl::unique_fd dst_fd(open(path.c_str(), O_RDWR | O_SYNC));
    ASSERT_TRUE(dst_fd.is_valid()) << strerror(errno);
    EXPECT_EQ(sendfile(dst_fd.get(), src_file.fd(), nullptr, copy_size),
              static_cast<ssize_t>(copy_size));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
  }

  // EIO from FUSE_FSYNC propagates to write(), splice(), sendfile(), and copy_file_range(), and
  // suppresses IN_MODIFY.
  {
    fbl::unique_fd inotify_fd(inotify_init1(IN_NONBLOCK | IN_CLOEXEC));
    ASSERT_TRUE(inotify_fd.is_valid()) << strerror(errno);
    ASSERT_GE(inotify_add_watch(inotify_fd.get(), path.c_str(), IN_MODIFY), 0) << strerror(errno);

    fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_SYNC));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);

    server->SetFsyncError(EIO);
    ASSERT_EQ(lseek(fd.get(), 0, SEEK_CUR), 0);
    EXPECT_THAT(write(fd.get(), kPayload, kPayloadLen), SyscallFailsWithErrno(EIO));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
    EXPECT_EQ(lseek(fd.get(), 0, SEEK_CUR), 0);

    {
      fbl::unique_fd dsync_fd(open(path.c_str(), O_RDWR | O_DSYNC));
      ASSERT_TRUE(dsync_fd.is_valid()) << strerror(errno);
      ASSERT_EQ(lseek(dsync_fd.get(), 0, SEEK_CUR), 0);
      EXPECT_THAT(write(dsync_fd.get(), kPayload, kPayloadLen), SyscallFailsWithErrno(EIO));
      EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(FUSE_FSYNC_FDATASYNC));
      EXPECT_EQ(lseek(dsync_fd.get(), 0, SEEK_CUR), 0);
    }

    {
      fbl::unique_fd append_fd(open(path.c_str(), O_RDWR | O_APPEND | O_SYNC));
      ASSERT_TRUE(append_fd.is_valid()) << strerror(errno);
      ASSERT_EQ(lseek(append_fd.get(), 0, SEEK_CUR), 0);
      EXPECT_THAT(write(append_fd.get(), kPayload, kPayloadLen), SyscallFailsWithErrno(EIO));
      EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
      EXPECT_EQ(lseek(append_fd.get(), 0, SEEK_CUR), 0);
    }

    char event_buf[256];
    EXPECT_THAT(read(inotify_fd.get(), event_buf, sizeof(event_buf)),
                SyscallFailsWithErrno(EAGAIN));

    test_helper::ScopedPipe pipe;
    ASSERT_EQ(write(pipe.WriteSide().get(), kPayload, kPayloadLen),
              static_cast<ssize_t>(kPayloadLen));

    EXPECT_THAT(splice(pipe.ReadSide().get(), nullptr, fd.get(), nullptr, kPayloadLen, 0),
                SyscallFailsWithErrno(EIO));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
    EXPECT_EQ(lseek(fd.get(), 0, SEEK_CUR), 0);
    EXPECT_THAT(read(inotify_fd.get(), event_buf, sizeof(event_buf)),
                SyscallFailsWithErrno(EAGAIN));

    test_helper::ScopedTempFD sendfile_src;
    ASSERT_TRUE(sendfile_src);
    ASSERT_EQ(write(sendfile_src.fd(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
    off_t off_in = 0;
    EXPECT_THAT(sendfile(fd.get(), sendfile_src.fd(), &off_in, kPayloadLen),
                SyscallFailsWithErrno(EIO));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
    EXPECT_EQ(off_in, 0);
    EXPECT_THAT(read(inotify_fd.get(), event_buf, sizeof(event_buf)),
                SyscallFailsWithErrno(EAGAIN));

    fbl::unique_fd copy_src_fd(open(copy_src_path.c_str(), O_RDONLY));
    ASSERT_TRUE(copy_src_fd.is_valid()) << strerror(errno);
    off_t copy_off_in = 0;
    off_t copy_off_out = 0;
    EXPECT_THAT(syscall(__NR_copy_file_range, copy_src_fd.get(), &copy_off_in, fd.get(),
                        &copy_off_out, kPayloadLen, 0),
                SyscallFailsWithErrno(EIO));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
    EXPECT_EQ(copy_off_in, 0);
    EXPECT_EQ(copy_off_out, 0);
    EXPECT_THAT(read(inotify_fd.get(), event_buf, sizeof(event_buf)),
                SyscallFailsWithErrno(EAGAIN));

    server->SetFsyncError(0);
    EXPECT_EQ(write(fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
    ssize_t event_len = read(inotify_fd.get(), event_buf, sizeof(event_buf));
    ASSERT_GE(event_len, static_cast<ssize_t>(sizeof(struct inotify_event))) << strerror(errno);
    struct inotify_event event = {};
    memcpy(&event, event_buf, sizeof(event));
    EXPECT_NE(event.mask & IN_MODIFY, 0u);

    EXPECT_EQ(syscall(__NR_copy_file_range, copy_src_fd.get(), &copy_off_in, fd.get(),
                      &copy_off_out, kPayloadLen, 0),
              static_cast<ssize_t>(kPayloadLen));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
    EXPECT_EQ(copy_off_in, static_cast<off_t>(kPayloadLen));
    EXPECT_EQ(copy_off_out, static_cast<off_t>(kPayloadLen));
    event_len = read(inotify_fd.get(), event_buf, sizeof(event_buf));
    ASSERT_GE(event_len, static_cast<ssize_t>(sizeof(struct inotify_event))) << strerror(errno);
    memcpy(&event, event_buf, sizeof(event));
    EXPECT_NE(event.mask & IN_MODIFY, 0u);

    const off_t offset_before_splice = lseek(fd.get(), 0, SEEK_CUR);
    ASSERT_GE(offset_before_splice, 0) << strerror(errno);
    ASSERT_EQ(write(pipe.WriteSide().get(), kPayload, kPayloadLen),
              static_cast<ssize_t>(kPayloadLen));
    EXPECT_EQ(splice(pipe.ReadSide().get(), nullptr, fd.get(), nullptr, kPayloadLen, 0),
              static_cast<ssize_t>(kPayloadLen));
    EXPECT_THAT(server->TakeFsyncFlags(), testing::ElementsAre(0u));
    EXPECT_EQ(lseek(fd.get(), 0, SEEK_CUR), offset_before_splice + static_cast<off_t>(kPayloadLen));
    event_len = read(inotify_fd.get(), event_buf, sizeof(event_buf));
    ASSERT_GE(event_len, static_cast<ssize_t>(sizeof(struct inotify_event))) << strerror(errno);
    memcpy(&event, event_buf, sizeof(event));
    EXPECT_NE(event.mask & IN_MODIFY, 0u);
  }
}

TEST_F(FuseServerTest, WriteOSyncAndODSyncIgnoresFsyncEnosys) {
  class EnosysFsyncServer : public FuseServer {
   public:
    int fsync_calls() const { return fsync_calls_.load(std::memory_order_relaxed); }

   protected:
    testing::AssertionResult HandleFsync(const std::shared_ptr<Node>& node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_fsync_in* fsync_in) override {
      fsync_calls_.fetch_add(1, std::memory_order_relaxed);
      return FuseServer::HandleFsync(node, in_header, fsync_in);
    }

   private:
    testing::AssertionResult HandleWrite(std::shared_ptr<Node> node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_write_in* write_in,
                                         const void* buffer) override {
      max_size_ = std::max(max_size_, static_cast<size_t>(write_in->offset) + write_in->size);
      node->SetSize(max_size_);
      fuse_write_out write_out = {
          .size = write_in->size,
      };
      return WriteStructResponse(in_header, write_out);
    }

    size_t max_size_ = 0;
    std::atomic_int fsync_calls_ = 0;
  };

  auto server = std::make_shared<EnosysFsyncServer>();
  std::shared_ptr<File> file = server->fs().AddFileAtRoot("sync_enosys_file");
  ASSERT_TRUE(file);
  file->SetPermissions(0666);

  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  const std::string path = GetMountDir() + "/sync_enosys_file";
  constexpr char kPayload[] = "hello";
  constexpr size_t kPayloadLen = sizeof(kPayload) - 1;

  fbl::unique_fd sync_fd(open(path.c_str(), O_RDWR | O_SYNC));
  ASSERT_TRUE(sync_fd.is_valid()) << strerror(errno);
  EXPECT_EQ(write(sync_fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
  EXPECT_EQ(server->fsync_calls(), 1);

  // Subsequent O_SYNC / O_DSYNC writes succeed and skip FUSE_FSYNC once ENOSYS is cached.
  EXPECT_EQ(write(sync_fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
  EXPECT_EQ(server->fsync_calls(), 1);

  fbl::unique_fd dsync_fd(open(path.c_str(), O_RDWR | O_DSYNC));
  ASSERT_TRUE(dsync_fd.is_valid()) << strerror(errno);
  EXPECT_EQ(write(dsync_fd.get(), kPayload, kPayloadLen), static_cast<ssize_t>(kPayloadLen));
  EXPECT_EQ(server->fsync_calls(), 1);
}

namespace {

testing::AssertionResult MakeUnixAddr(const std::string& path, struct sockaddr_un* addr,
                                      socklen_t* addr_len) {
  if (path.size() >= sizeof(addr->sun_path)) {
    return testing::AssertionFailure() << "UNIX socket path too long: " << path;
  }
  memset(addr, 0, sizeof(*addr));
  addr->sun_family = AF_UNIX;
  memcpy(addr->sun_path, path.c_str(), path.size() + 1);
  *addr_len = static_cast<socklen_t>(offsetof(struct sockaddr_un, sun_path) + path.size() + 1);
  return testing::AssertionSuccess();
}

void VerifyUnixSocketRoundTrip(const std::string& path, int listener_fd, std::string_view payload) {
  struct sockaddr_un addr = {};
  socklen_t addr_len = 0;
  ASSERT_TRUE(MakeUnixAddr(path, &addr, &addr_len));

  fbl::unique_fd client(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(client.is_valid()) << strerror(errno);
  ASSERT_THAT(connect(client.get(), reinterpret_cast<const struct sockaddr*>(&addr), addr_len),
              SyscallSucceeds());

  fbl::unique_fd accepted(accept(listener_fd, nullptr, nullptr));
  ASSERT_TRUE(accepted.is_valid()) << strerror(errno);

  ASSERT_EQ(send(client.get(), payload.data(), payload.size(), 0),
            static_cast<ssize_t>(payload.size()))
      << strerror(errno);

  std::string received(payload.size(), '\0');
  ASSERT_EQ(recv(accepted.get(), received.data(), received.size(), MSG_WAITALL),
            static_cast<ssize_t>(received.size()))
      << strerror(errno);
  EXPECT_EQ(received, payload);
}

class SocketNode : public Node {
 public:
  explicit SocketNode(uint64_t id) : Node(S_IFSOCK, id) {}
};

class DistinctSocketServer : public FuseServer {
 protected:
  testing::AssertionResult HandleMknod(const std::shared_ptr<Node>& dir_node,
                                       const struct fuse_in_header& in_header,
                                       const struct fuse_mknod_in* mknod_in,
                                       const char* name) override {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (!dir) {
      return WriteDataFreeResponse(in_header, -ENOTDIR);
    }
    if (!S_ISSOCK(mknod_in->mode)) {
      return FuseServer::HandleMknod(dir_node, in_header, mknod_in, name);
    }

    std::shared_ptr<SocketNode> node = fs().AddNodeAt<SocketNode>(
        dir, std::string(name),
        [](uint64_t nodeid) { return std::make_shared<SocketNode>(nodeid); });
    node->SetPermissions(mknod_in->mode & 07777u);
    node->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
    node->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());

    fuse_entry_out entry_out = {};
    node->PopulateEntry(entry_out);
    return WriteStructResponse(in_header, entry_out);
  }
};

TEST_F(FuseServerTest, UnixSocketBindDistinctNodeIds) {
  auto server = std::make_shared<DistinctSocketServer>();
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  const std::string path1 = GetMountDir() + "/sock1";
  const std::string path2 = GetMountDir() + "/sock2";

  struct sockaddr_un addr1 = {};
  socklen_t addr1_len = 0;
  ASSERT_TRUE(MakeUnixAddr(path1, &addr1, &addr1_len));

  struct sockaddr_un addr2 = {};
  socklen_t addr2_len = 0;
  ASSERT_TRUE(MakeUnixAddr(path2, &addr2, &addr2_len));

  fbl::unique_fd sock1(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(sock1.is_valid()) << strerror(errno);
  ASSERT_THAT(bind(sock1.get(), reinterpret_cast<const struct sockaddr*>(&addr1), addr1_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(sock1.get(), 5), SyscallSucceeds());

  fbl::unique_fd sock2(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(sock2.is_valid()) << strerror(errno);
  ASSERT_THAT(bind(sock2.get(), reinterpret_cast<const struct sockaddr*>(&addr2), addr2_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(sock2.get(), 5), SyscallSucceeds());

  struct stat st1 = {};
  struct stat st2 = {};
  ASSERT_THAT(stat(path1.c_str(), &st1), SyscallSucceeds());
  ASSERT_THAT(stat(path2.c_str(), &st2), SyscallSucceeds());
  EXPECT_TRUE(S_ISSOCK(st1.st_mode));
  EXPECT_TRUE(S_ISSOCK(st2.st_mode));
  EXPECT_NE(st1.st_ino, st2.st_ino);

  ASSERT_NO_FATAL_FAILURE(VerifyUnixSocketRoundTrip(path1, sock1.get(), "one"));
  ASSERT_NO_FATAL_FAILURE(VerifyUnixSocketRoundTrip(path2, sock2.get(), "two"));
}

TEST_F(FuseServerTest, UnixSocketBindUnboundCachedNodeIdSucceeds) {
  class UnboundCachedSocketServer : public DistinctSocketServer {
   public:
    UnboundCachedSocketServer() {
      unbound_socket_ = fs().AddNodeAt<SocketNode>(
          fs().RootDir(), "cached_unbound",
          [](uint64_t nodeid) { return std::make_shared<SocketNode>(nodeid); });
      unbound_socket_->SetPermissions(0666u);
      unbound_socket_->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
      unbound_socket_->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
    }

   protected:
    testing::AssertionResult HandleMknod(const std::shared_ptr<Node>& dir_node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_mknod_in* mknod_in,
                                         const char* name) override {
      const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
      if (dir && S_ISSOCK(mknod_in->mode) && strcmp(name, "bound_alias") == 0) {
        dir->AddChild(name, unbound_socket_);
        unbound_socket_->IncrementNlink();
        fuse_entry_out entry_out = {};
        unbound_socket_->PopulateEntry(entry_out);
        return WriteStructResponse(in_header, entry_out);
      }
      return DistinctSocketServer::HandleMknod(dir_node, in_header, mknod_in, name);
    }

   private:
    std::shared_ptr<SocketNode> unbound_socket_;
  };

  auto server = std::make_shared<UnboundCachedSocketServer>();
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  const std::string cached_path = GetMountDir() + "/cached_unbound";
  const std::string alias_path = GetMountDir() + "/bound_alias";

  // Populate the VFS node cache with the unbound socket node before calling bind().
  struct stat st_cached = {};
  ASSERT_THAT(stat(cached_path.c_str(), &st_cached), SyscallSucceeds());
  EXPECT_TRUE(S_ISSOCK(st_cached.st_mode));

  struct sockaddr_un alias_addr = {};
  socklen_t alias_len = 0;
  ASSERT_TRUE(MakeUnixAddr(alias_path, &alias_addr, &alias_len));

  fbl::unique_fd sock(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(sock.is_valid()) << strerror(errno);
  ASSERT_THAT(bind(sock.get(), reinterpret_cast<const struct sockaddr*>(&alias_addr), alias_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(sock.get(), 5), SyscallSucceeds());

  struct stat st_alias = {};
  ASSERT_THAT(stat(alias_path.c_str(), &st_alias), SyscallSucceeds());
  EXPECT_TRUE(S_ISSOCK(st_alias.st_mode));
  EXPECT_EQ(st_alias.st_ino, st_cached.st_ino);

  ASSERT_NO_FATAL_FAILURE(VerifyUnixSocketRoundTrip(alias_path, sock.get(), "unbound_ok"));
}

class DuplicateSocketNodeIdServer : public DistinctSocketServer {
 public:
  uint64_t WaitForDupForget(uint64_t min_nlookup = 2) {
    std::unique_lock guard(forget_mtx_);
    forget_cv_.wait(guard, [&] { return dup_forget_nlookup_ >= min_nlookup; });
    return dup_forget_nlookup_;
  }

 protected:
  testing::AssertionResult HandleMknod(const std::shared_ptr<Node>& dir_node,
                                       const struct fuse_in_header& in_header,
                                       const struct fuse_mknod_in* mknod_in,
                                       const char* name) override {
    const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
    if (dir && S_ISSOCK(mknod_in->mode)) {
      if (strcmp(name, "dup1") == 0) {
        dup_socket_ = fs().AddNodeAt<SocketNode>(dir, std::string(name), [](uint64_t nodeid) {
          return std::make_shared<SocketNode>(nodeid);
        });
        dup_socket_->SetPermissions(0666u);
        dup_socket_->SetEntryValidDuration(std::numeric_limits<uint64_t>::max());
        dup_socket_->SetAttrValidDuration(std::numeric_limits<uint64_t>::max());
        fuse_entry_out entry_out = {};
        dup_socket_->PopulateEntry(entry_out);
        {
          std::scoped_lock guard(forget_mtx_);
          dup_nodeid_ = entry_out.nodeid;
        }
        return WriteStructResponse(in_header, entry_out);
      }
      if (strcmp(name, "dup2") == 0 && dup_socket_) {
        // Return the exact same (nodeid, generation) with S_IFSOCK as dup1, but with altered
        // permissions so we can verify Starnix rejects the duplicate before updating cached attrs.
        dir->AddChild(name, dup_socket_);
        dup_socket_->IncrementNlink();
        fuse_entry_out entry_out = {};
        dup_socket_->PopulateEntry(entry_out);
        entry_out.attr.mode = static_cast<uint32_t>(S_IFSOCK) | 0600u;
        return WriteStructResponse(in_header, entry_out);
      }
    }
    return DistinctSocketServer::HandleMknod(dir_node, in_header, mknod_in, name);
  }

  testing::AssertionResult HandleForget(const struct fuse_in_header& in_header,
                                        const struct fuse_forget_in* forget_in) override {
    RecordForget(in_header.nodeid, forget_in->nlookup);
    return testing::AssertionSuccess();
  }

  testing::AssertionResult HandleBatchForget(const struct fuse_in_header& in_header,
                                             const struct fuse_batch_forget_in* batch_forget_in,
                                             const std::vector<fuse_forget_one>& forgets) override {
    for (const fuse_forget_one& forget : forgets) {
      RecordForget(forget.nodeid, forget.nlookup);
    }
    return testing::AssertionSuccess();
  }

 private:
  void RecordForget(uint64_t nodeid, uint64_t nlookup) {
    std::scoped_lock guard(forget_mtx_);
    if (dup_nodeid_.has_value() && nodeid == *dup_nodeid_) {
      dup_forget_nlookup_ += nlookup;
      forget_cv_.notify_all();
    }
  }

  std::shared_ptr<SocketNode> dup_socket_;
  std::mutex forget_mtx_;
  std::condition_variable forget_cv_;
  std::optional<uint64_t> dup_nodeid_;
  uint64_t dup_forget_nlookup_ = 0;
};

TEST_F(FuseServerTest, UnixSocketBindDuplicateNodeIdDoesNotPanic) {
  auto server = std::make_shared<DuplicateSocketNodeIdServer>();
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  const std::string dup1_path = GetMountDir() + "/dup1";
  const std::string dup2_path = GetMountDir() + "/dup2";
  const std::string after_dup_path = GetMountDir() + "/after_dup";

  struct sockaddr_un dup1_addr = {};
  socklen_t dup1_len = 0;
  ASSERT_TRUE(MakeUnixAddr(dup1_path, &dup1_addr, &dup1_len));

  struct sockaddr_un dup2_addr = {};
  socklen_t dup2_len = 0;
  ASSERT_TRUE(MakeUnixAddr(dup2_path, &dup2_addr, &dup2_len));

  struct sockaddr_un after_dup_addr = {};
  socklen_t after_dup_len = 0;
  ASSERT_TRUE(MakeUnixAddr(after_dup_path, &after_dup_addr, &after_dup_len));

  fbl::unique_fd sock1(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(sock1.is_valid()) << strerror(errno);
  ASSERT_THAT(bind(sock1.get(), reinterpret_cast<const struct sockaddr*>(&dup1_addr), dup1_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(sock1.get(), 5), SyscallSucceeds());

  struct stat st_before = {};
  ASSERT_THAT(stat(dup1_path.c_str(), &st_before), SyscallSucceeds());
  EXPECT_TRUE(S_ISSOCK(st_before.st_mode));
  EXPECT_EQ(st_before.st_mode & 0777u, 0666u);

  fbl::unique_fd sock2(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(sock2.is_valid()) << strerror(errno);
  int dup2_bind_res =
      bind(sock2.get(), reinterpret_cast<const struct sockaddr*>(&dup2_addr), dup2_len);
  int dup2_bind_errno = errno;

  if (test_helper::IsStarnix()) {
    // Starnix tracks a single bound socket per FsNode and rejects FUSE_MKNOD socket replies that
    // alias an already-bound socket node with EIO, whereas Linux permits multiple sockets to bind
    // to an aliased socket inode.
    EXPECT_EQ(dup2_bind_res, -1);
    EXPECT_EQ(dup2_bind_errno, EIO);
  }

  if (dup2_bind_res == -1) {
    // Rejecting dup2 must not overwrite dup1's cached attributes.
    struct stat st_after = {};
    ASSERT_THAT(stat(dup1_path.c_str(), &st_after), SyscallSucceeds());
    EXPECT_EQ(st_after.st_mode & 0777u, 0666u);

    // Because sock2's duplicate bind failed cleanly, sock2 remains unbound and can bind elsewhere.
    ASSERT_THAT(
        bind(sock2.get(), reinterpret_cast<const struct sockaddr*>(&after_dup_addr), after_dup_len),
        SyscallSucceeds());
    ASSERT_THAT(listen(sock2.get(), 5), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(VerifyUnixSocketRoundTrip(after_dup_path, sock2.get(), "after_dup"));
  } else {
    // If the host kernel allowed binding a second socket to the aliased inode, close it so it
    // does not shadow sock1 when connecting to dup1 below.
    sock2.reset();
  }

  // The first bound socket must remain healthy and accept connections.
  ASSERT_NO_FATAL_FAILURE(VerifyUnixSocketRoundTrip(dup1_path, sock1.get(), "still_alive"));

  // Drop all references to the duplicated socket node and confirm FUSE_FORGET balances both
  // successful FUSE_MKNOD replies from the daemon.
  sock1.reset();
  sock2.reset();
  ASSERT_THAT(unlink(dup1_path.c_str()), SyscallSucceeds());
  if (dup2_bind_res == 0) {
    ASSERT_THAT(unlink(dup2_path.c_str()), SyscallSucceeds());
  }
  EXPECT_EQ(server->WaitForDupForget(), 2u);
}

TEST_F(FuseServerTest, MknodDuplicateBoundSocketNodeIdReturnsEio) {
  auto server = std::make_shared<DuplicateSocketNodeIdServer>();
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  const std::string dup1_path = GetMountDir() + "/dup1";
  const std::string dup2_path = GetMountDir() + "/dup2";

  struct sockaddr_un dup1_addr = {};
  socklen_t dup1_len = 0;
  ASSERT_TRUE(MakeUnixAddr(dup1_path, &dup1_addr, &dup1_len));

  fbl::unique_fd sock1(socket(AF_UNIX, SOCK_STREAM, 0));
  ASSERT_TRUE(sock1.is_valid()) << strerror(errno);
  ASSERT_THAT(bind(sock1.get(), reinterpret_cast<const struct sockaddr*>(&dup1_addr), dup1_len),
              SyscallSucceeds());
  ASSERT_THAT(listen(sock1.get(), 5), SyscallSucceeds());

  // Plain mknod(S_IFSOCK) reusing an already-bound socket's node ID also fails with EIO on Starnix
  // without overwriting cached attributes or disrupting the bound socket.
  int mknod_res = mknod(dup2_path.c_str(), S_IFSOCK | 0600u, 0);
  int mknod_errno = errno;
  if (test_helper::IsStarnix()) {
    EXPECT_EQ(mknod_res, -1);
    EXPECT_EQ(mknod_errno, EIO);
  }
  if (mknod_res == -1) {
    struct stat st = {};
    ASSERT_THAT(stat(dup1_path.c_str(), &st), SyscallSucceeds());
    EXPECT_EQ(st.st_mode & 0777u, 0666u);
  }

  ASSERT_NO_FATAL_FAILURE(VerifyUnixSocketRoundTrip(dup1_path, sock1.get(), "still_alive"));

  sock1.reset();
  ASSERT_THAT(unlink(dup1_path.c_str()), SyscallSucceeds());
  if (mknod_res == 0) {
    ASSERT_THAT(unlink(dup2_path.c_str()), SyscallSucceeds());
  }
  EXPECT_EQ(server->WaitForDupForget(), 2u);
}

TEST_F(FuseServerTest, CaseInsensitiveRegularFileCreateReusesNodeId) {
  class CaseInsensitiveRegularFileServer : public FuseServer {
   public:
    void SetRejectCreateWithEnosys(bool reject) {
      reject_create_with_enosys_.store(reject, std::memory_order_relaxed);
    }

   protected:
    testing::AssertionResult HandleCreate(const std::shared_ptr<Node>& dir_node,
                                          const struct fuse_in_header& in_header,
                                          const struct fuse_create_in* create_in,
                                          const char* name) override {
      if (reject_create_with_enosys_.load(std::memory_order_relaxed)) {
        return WriteDataFreeResponse(in_header, -ENOSYS);
      }
      const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
      if (!dir) {
        return WriteDataFreeResponse(in_header, -ENOTDIR);
      }

      std::shared_ptr<File> node = FindOrCreateFile(dir, name);
      struct {
        fuse_entry_out entry_out;
        fuse_open_out open_out;
      } response = {};
      node->PopulateEntry(response.entry_out);
      response.open_out.fh = GetNextFileHandle();
      return WriteStructResponse(in_header, response);
    }

    testing::AssertionResult HandleMknod(const std::shared_ptr<Node>& dir_node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_mknod_in* mknod_in,
                                         const char* name) override {
      const std::shared_ptr dir = std::dynamic_pointer_cast<Directory>(dir_node);
      if (!dir) {
        return WriteDataFreeResponse(in_header, -ENOTDIR);
      }
      if (!S_ISREG(mknod_in->mode)) {
        return FuseServer::HandleMknod(dir_node, in_header, mknod_in, name);
      }

      std::shared_ptr<File> node = FindOrCreateFile(dir, name);
      fuse_entry_out entry_out = {};
      node->PopulateEntry(entry_out);
      return WriteStructResponse(in_header, entry_out);
    }

   private:
    testing::AssertionResult HandleWrite(std::shared_ptr<Node> node,
                                         const struct fuse_in_header& in_header,
                                         const struct fuse_write_in* write_in,
                                         const void* buffer) override {
      std::scoped_lock guard(data_mtx_);
      std::string& content = contents_[in_header.nodeid];
      size_t end = static_cast<size_t>(write_in->offset) + write_in->size;
      if (content.size() < end) {
        content.resize(end);
      }
      memcpy(content.data() + write_in->offset, buffer, write_in->size);
      node->SetSize(content.size());

      fuse_write_out write_out = {
          .size = write_in->size,
      };
      return WriteStructResponse(in_header, write_out);
    }

    testing::AssertionResult HandleRead(std::shared_ptr<Node> node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_read_in* read_in) override {
      std::scoped_lock guard(data_mtx_);
      const std::string& content = contents_[in_header.nodeid];
      if (read_in->offset >= content.size()) {
        return WriteDataResponse(in_header, nullptr, 0);
      }
      size_t available = content.size() - static_cast<size_t>(read_in->offset);
      size_t to_read = std::min<size_t>(read_in->size, available);
      return WriteDataResponse(in_header, content.data() + read_in->offset, to_read);
    }

    std::shared_ptr<File> FindOrCreateFile(const std::shared_ptr<Directory>& dir,
                                           const char* name) {
      std::scoped_lock guard(files_mtx_);
      for (const auto& [existing_name, existing_file] : files_) {
        if (strcasecmp(existing_name.c_str(), name) == 0) {
          return existing_file;
        }
      }
      std::shared_ptr<File> node = fs().AddFileAt(dir, std::string(name));
      node->SetPermissions(0644u);
      node->SetEntryValidDuration(60);
      node->SetAttrValidDuration(60);
      files_.emplace_back(name, node);
      return node;
    }

    std::atomic_bool reject_create_with_enosys_ = false;
    std::mutex files_mtx_;
    std::vector<std::pair<std::string, std::shared_ptr<File>>> files_;
    std::mutex data_mtx_;
    std::unordered_map<uint64_t, std::string> contents_;
  };

  auto server = std::make_shared<CaseInsensitiveRegularFileServer>();
  ASSERT_TRUE(Mount(server));
  server->WaitForInit();

  auto verify_case_insensitive_create = [&](const std::string& lower_name,
                                            const std::string& upper_name,
                                            std::string_view payload) {
    const std::string lower_path = GetMountDir() + "/" + lower_name;
    const std::string upper_path = GetMountDir() + "/" + upper_name;

    fbl::unique_fd lower_fd(open(lower_path.c_str(), O_RDWR | O_CREAT, 0644));
    ASSERT_TRUE(lower_fd.is_valid()) << strerror(errno);
    ASSERT_EQ(write(lower_fd.get(), payload.data(), payload.size()),
              static_cast<ssize_t>(payload.size()))
        << strerror(errno);

    fbl::unique_fd upper_fd(open(upper_path.c_str(), O_RDWR | O_CREAT, 0644));
    ASSERT_TRUE(upper_fd.is_valid()) << strerror(errno);

    struct stat lower_st = {};
    struct stat upper_st = {};
    ASSERT_THAT(fstat(lower_fd.get(), &lower_st), SyscallSucceeds());
    ASSERT_THAT(fstat(upper_fd.get(), &upper_st), SyscallSucceeds());
    EXPECT_EQ(lower_st.st_ino, upper_st.st_ino);

    std::string buf(payload.size() + 1, '\0');
    ASSERT_EQ(read(upper_fd.get(), buf.data(), buf.size()), static_cast<ssize_t>(payload.size()))
        << strerror(errno);
    EXPECT_EQ(std::string_view(buf.data(), payload.size()), payload);
  };

  // Exercise FUSE_CREATE reusing a cached regular file's nodeid on a case-insensitive create.
  ASSERT_NO_FATAL_FAILURE(verify_case_insensitive_create("media_file", "MEDIA_FILE", "hello"));

  // Also exercise the FUSE_MKNOD fallback path for S_IFREG when FUSE_CREATE returns ENOSYS.
  server->SetRejectCreateWithEnosys(true);
  ASSERT_NO_FATAL_FAILURE(
      verify_case_insensitive_create("fallback_file", "FALLBACK_FILE", "world"));
}

// Verifies the Linux invariant that FUSE request headers (`fuse_in_header.{uid, gid}`) carry the
// calling task's active filesystem UID and GID (`fsuid`/`fsgid`) rather than its real UID and GID
// across `FUSE_LOOKUP`, `FUSE_OPEN`, and `FUSE_ACCESS` (`faccessat2` with `AT_EACCESS`), while
// `faccessat` without `AT_EACCESS` temporarily overrides credentials to the caller's real IDs.
// Covers three credential configurations on an `allow_other` mount:
// 1. Control: real, effective, saved, and filesystem IDs all set to the target pair.
// 2. `setfsuid`/`setfsgid`: root task (ruid=rgid=euid=egid=0) updating only `fsuid`/`fsgid`.
// 3. `seteuid`/`setegid`: root task (ruid=rgid=0) updating effective (and thus filesystem) IDs.
TEST_F(FuseServerTest, RequestHeadersUseFilesystemIds) {
  SKIP_UNLESS_PRIVILEGED(test_helper::CanSwitchUids());

  struct RecordedCreds {
    uint32_t uid;
    uint32_t gid;
  };

  class RecordingCredsFuseServer : public FuseServer {
   public:
    void SetTargetNode(std::shared_ptr<Node> target) { target_ = std::move(target); }

    void Clear() {
      std::scoped_lock guard(creds_mtx_);
      lookup_creds_.clear();
      open_creds_.clear();
      access_creds_.clear();
    }

    std::vector<RecordedCreds> LookupCreds() {
      std::scoped_lock guard(creds_mtx_);
      return lookup_creds_;
    }

    std::vector<RecordedCreds> OpenCreds() {
      std::scoped_lock guard(creds_mtx_);
      return open_creds_;
    }

    std::vector<RecordedCreds> AccessCreds() {
      std::scoped_lock guard(creds_mtx_);
      return access_creds_;
    }

   protected:
    testing::AssertionResult HandleLookup(const std::shared_ptr<Node>& node,
                                          const struct fuse_in_header& in_header,
                                          const char* name) override {
      if (std::string_view(name) == "target") {
        std::scoped_lock guard(creds_mtx_);
        lookup_creds_.push_back({.uid = in_header.uid, .gid = in_header.gid});
      }
      return FuseServer::HandleLookup(node, in_header, name);
    }

    testing::AssertionResult HandleOpen(const std::shared_ptr<Node>& node,
                                        const struct fuse_in_header& in_header,
                                        const struct fuse_open_in* open_in) override {
      if (node == target_) {
        std::scoped_lock guard(creds_mtx_);
        open_creds_.push_back({.uid = in_header.uid, .gid = in_header.gid});
      }
      return FuseServer::HandleOpen(node, in_header, open_in);
    }

    testing::AssertionResult HandleAccess(const std::shared_ptr<Node>& node,
                                          const struct fuse_in_header& in_header,
                                          const struct fuse_access_in* access_in) override {
      if (node == target_) {
        std::scoped_lock guard(creds_mtx_);
        access_creds_.push_back({.uid = in_header.uid, .gid = in_header.gid});
      }
      return FuseServer::HandleAccess(node, in_header, access_in);
    }

   private:
    std::shared_ptr<Node> target_;
    std::mutex creds_mtx_;
    std::vector<RecordedCreds> lookup_creds_ __TA_GUARDED(creds_mtx_);
    std::vector<RecordedCreds> open_creds_ __TA_GUARDED(creds_mtx_);
    std::vector<RecordedCreds> access_creds_ __TA_GUARDED(creds_mtx_);
  };

  auto server = std::make_shared<RecordingCredsFuseServer>();
  std::shared_ptr<File> target = server->fs().AddFileAtRoot("target");
  ASSERT_TRUE(target);
  server->SetTargetNode(target);

  ASSERT_TRUE(Mount(server, /*mount_flags=*/0, "allow_other"));
  server->WaitForInit();

  // Open the mount root before dropping credentials so unprivileged children do not need search
  // permission on parent temporary directories.
  fbl::unique_fd mount_fd(open(GetMountDir().c_str(), O_RDONLY | O_DIRECTORY));
  ASSERT_TRUE(mount_fd.is_valid()) << strerror(errno);

  auto run_in_child = [&](const std::function<void()>& apply_creds,
                          const std::function<void()>& action) {
    server->Clear();

    test_helper::ForkHelper fork_helper;
    fork_helper.RunInForkedProcess([&] {
      ASSERT_NO_FATAL_FAILURE(apply_creds());
      action();
    });
    ASSERT_TRUE(fork_helper.WaitForChildren());
  };

  auto expect_all_match = [](const char* op_name, const std::vector<RecordedCreds>& recorded,
                             uid_t expected_uid, gid_t expected_gid) {
    SCOPED_TRACE(op_name);
    ASSERT_FALSE(recorded.empty());
    for (const RecordedCreds& creds : recorded) {
      EXPECT_EQ(creds.uid, static_cast<uint32_t>(expected_uid));
      EXPECT_EQ(creds.gid, static_cast<uint32_t>(expected_gid));
    }
  };

  auto run_case = [&](const char* label, uid_t expected_fs_uid, gid_t expected_fs_gid,
                      uid_t expected_real_uid, gid_t expected_real_gid,
                      const std::function<void()>& apply_creds) {
    SCOPED_TRACE(label);

    ASSERT_NO_FATAL_FAILURE(run_in_child(apply_creds, [&] {
      fbl::unique_fd fd(openat(mount_fd.get(), "target", O_RDONLY));
      ASSERT_TRUE(fd.is_valid()) << strerror(errno);
      fd.reset();

      ASSERT_EQ(syscall(SYS_faccessat2, mount_fd.get(), "target", R_OK, AT_EACCESS), 0)
          << strerror(errno);
    }));
    expect_all_match("FUSE_LOOKUP (fscred)", server->LookupCreds(), expected_fs_uid,
                     expected_fs_gid);
    expect_all_match("FUSE_OPEN (fscred)", server->OpenCreds(), expected_fs_uid, expected_fs_gid);
    expect_all_match("FUSE_ACCESS (AT_EACCESS)", server->AccessCreds(), expected_fs_uid,
                     expected_fs_gid);

    // Without AT_EACCESS, faccessat overrides credentials to the caller's real UID and GID.
    ASSERT_NO_FATAL_FAILURE(run_in_child(apply_creds, [&] {
      ASSERT_EQ(faccessat(mount_fd.get(), "target", R_OK, 0), 0) << strerror(errno);
    }));
    expect_all_match("FUSE_LOOKUP (faccessat real)", server->LookupCreds(), expected_real_uid,
                     expected_real_gid);
    expect_all_match("FUSE_ACCESS (faccessat real)", server->AccessCreds(), expected_real_uid,
                     expected_real_gid);
  };

  constexpr uid_t kControlUid = 1201;
  constexpr gid_t kControlGid = 2201;
  run_case("control_setresuid", kControlUid, kControlGid, kControlUid, kControlGid, [&] {
    ASSERT_EQ(setresgid(kControlGid, kControlGid, kControlGid), 0) << strerror(errno);
    ASSERT_EQ(setresuid(kControlUid, kControlUid, kControlUid), 0) << strerror(errno);
  });

  constexpr uid_t kFsUid = 1202;
  constexpr gid_t kFsGid = 2202;
  run_case("setfsuid_setfsgid", kFsUid, kFsGid, /*expected_real_uid=*/0, /*expected_real_gid=*/0,
           [&] {
             ASSERT_EQ(setresgid(0, 0, 0), 0) << strerror(errno);
             ASSERT_EQ(setresuid(0, 0, 0), 0) << strerror(errno);
             ASSERT_EQ(setfsgid(kFsGid), 0);
             ASSERT_EQ(setfsgid(-1), static_cast<int>(kFsGid));
             ASSERT_EQ(setfsuid(kFsUid), 0);
             ASSERT_EQ(setfsuid(-1), static_cast<int>(kFsUid));
             ASSERT_EQ(getuid(), 0u);
             ASSERT_EQ(geteuid(), 0u);
             ASSERT_EQ(getgid(), 0u);
             ASSERT_EQ(getegid(), 0u);
           });

  constexpr uid_t kEffUid = 1203;
  constexpr gid_t kEffGid = 2203;
  run_case("seteuid_setegid", kEffUid, kEffGid, /*expected_real_uid=*/0, /*expected_real_gid=*/0,
           [&] {
             ASSERT_EQ(setresgid(0, 0, 0), 0) << strerror(errno);
             ASSERT_EQ(setresuid(0, 0, 0), 0) << strerror(errno);
             ASSERT_EQ(setegid(kEffGid), 0) << strerror(errno);
             ASSERT_EQ(seteuid(kEffUid), 0) << strerror(errno);
             ASSERT_EQ(getuid(), 0u);
             ASSERT_EQ(geteuid(), kEffUid);
             ASSERT_EQ(getgid(), 0u);
             ASSERT_EQ(getegid(), kEffGid);
           });
}

}  // namespace
