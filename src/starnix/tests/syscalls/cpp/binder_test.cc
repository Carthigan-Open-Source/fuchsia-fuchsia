// Copyright 2025 The Fuchsia Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <poll.h>
#include <stdint.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/ptrace.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <format>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/android/binder.h>
#include <linux/android/binderfs.h>
#include <linux/netlink.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/binder/common.h"
#include "src/starnix/tests/syscalls/cpp/binder/manager_provider_client_test.h"
#include "src/starnix/tests/syscalls/cpp/binder_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

#ifndef BINDER_FREEZE
struct binder_freeze_info {
  __u32 pid;
  __u32 enable;
  __u32 timeout_ms;
};

struct binder_frozen_status_info {
  __u32 pid;
  __u32 sync_recv;
  __u32 async_recv;
};

#define BINDER_FREEZE _IOW('b', 14, struct binder_freeze_info)
#define BINDER_GET_FROZEN_INFO _IOWR('b', 15, struct binder_frozen_status_info)
constexpr auto BR_FROZEN_REPLY = static_cast<binder_driver_return_protocol>(_IO('r', 18));
constexpr auto BR_TRANSACTION_PENDING_FROZEN =
    static_cast<binder_driver_return_protocol>(_IO('r', 20));
#endif

constexpr auto kBinderEnableOnewaySpamDetection = _IOW('b', 16, __u32);

bool skip_binder_tests = false;

class BinderTest : public ::testing::Test {
 public:
  static void SetUpTestSuite() {
    // The unshare() call will isolate the mount namespaces for the running
    // test process. This allows the Linux-based tests to execute syscalls with
    // root permissions, without fear of messing the environment up. While the
    // Starnix tests don't strictly need to unshare, it's beneficial to run the
    // same test binaries on Linux and on Starnix so we can be sure the semantics
    // match. As a side effect, this means that the mounted directories will not
    // be viewable in traditional ways, e.g. ffx component explore.
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    int rv = unshare(CLONE_NEWNS);
    if (rv == -1 && errno == EPERM) {
      // GTest does not support GTEST_SKIP() from a suite setup, so record that we want to skip
      // every test here and skip in SetUp().
      skip_binder_tests = true;
      return;
    }
    ASSERT_EQ(rv, 0) << "unshare(CLONE_NEWNS) failed: " << strerror(errno) << "(" << errno << ")";
  }

  void SetUp() override {
    if (skip_binder_tests) {
      GTEST_SKIP() << "Permission denied for unshare(CLONE_NEWNS), skipping suite.";
    }

    ASSERT_FALSE(temp_dir_.path().empty());

    // Listen to uevents during mount.
    uevent_fd_ = fbl::unique_fd(socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT));
    ASSERT_TRUE(uevent_fd_) << strerror(errno);

    int buf_sz = 16 * 1024 * 1024;
    ASSERT_THAT(setsockopt(uevent_fd_.get(), SOL_SOCKET, SO_RCVBUF, &buf_sz, sizeof(buf_sz)),
                SyscallSucceeds());

    struct sockaddr_nl addr = {
        .nl_family = AF_NETLINK,
        .nl_pid = 0,
        .nl_groups = 0xffffffff,
    };
    ASSERT_THAT(bind(uevent_fd_.get(), (struct sockaddr*)&addr, sizeof(addr)), SyscallSucceeds());

    // Mount sysfs to check for device presence.
    ASSERT_THAT(mkdir(TestPath("sys").c_str(), 0o700), SyscallSucceeds());
    sysfs_mount_ = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount("sysfs", TestPath("sys"), "sysfs", 0, nullptr));

    ASSERT_THAT(mkdir(TestPath("binderfs").c_str(), 0o700), SyscallSucceeds());
    auto binder_mount =
        test_helper::ScopedMount::Mount("binder", TestPath("binderfs"), "binder", 0, nullptr);
    if (binder_mount.is_error()) {
      ASSERT_EQ(binder_mount.error_value(), ENODEV);
      GTEST_SKIP() << "binderfs is not available, skipping test.";
    }
    binderfs_mount_ = std::move(binder_mount.value());
  }

  std::string TestPath(const char* path) const { return temp_dir_.path() + "/" + path; }

  fbl::unique_fd OpenBinder() const { return starnix_binder::OpenBinder(TestPath("binderfs")); }

  fbl::unique_fd OpenBinderControl() const {
    return fbl::unique_fd(open(TestPath("binderfs/binder-control").c_str(), O_RDWR | O_CLOEXEC));
  }

  void ExpectBinderCtlAddFails(std::string_view name, int expected_errno) const {
    fbl::unique_fd binder_control = OpenBinderControl();
    ASSERT_TRUE(binder_control) << strerror(errno);

    struct binderfs_device new_device = {};
    std::ranges::copy(name, new_device.name);
    EXPECT_THAT(ioctl(binder_control.get(), BINDER_CTL_ADD, &new_device),
                SyscallFailsWithErrno(expected_errno));
  }

  void ExpectTwoWayTransactionWithContextManager(const fbl::unique_fd& binder) const {
    test_helper::ForkHelper cm_helper;
    cm_helper.OnlyWaitForForkedChildren();
    cm_helper.KillChildrenOnDestroy();
    starnix_binder::ForkContextManager(
        cm_helper, TestPath("binderfs"), [](const fbl::unique_fd& cm_binder) {
          ASSERT_TRUE(
              starnix_binder::ReadUntil(cm_binder, BR_TRANSACTION).Contains(BR_TRANSACTION));
          EXPECT_THAT(starnix_binder::SendEmptyReply(cm_binder).commands,
                      testing::ElementsAre(BR_TRANSACTION_COMPLETE));
        });

    ASSERT_THAT(starnix_binder::ReadUntil(binder,
                                          starnix_binder::SendTwoWayTransaction(
                                              binder, starnix_binder::kServiceManagerHandle),
                                          BR_REPLY)
                    .commands,
                testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_REPLY));
    EXPECT_TRUE(cm_helper.WaitForChildren());
  }

  ::testing::AssertionResult NoUeventReceived() {
    char buffer[4096];
    ssize_t bytes = recv(uevent_fd_.get(), buffer, sizeof(buffer), MSG_DONTWAIT);
    if (bytes != -1) {
      return ::testing::AssertionFailure() << "Received uevent";
    } else if (errno != EAGAIN && errno != EWOULDBLOCK) {
      return ::testing::AssertionFailure() << "Recv failed: " << strerror(errno);
    } else {
      return ::testing::AssertionSuccess();
    }
  }

 private:
  test_helper::ScopedTempDir temp_dir_;
  test_helper::ScopedMount sysfs_mount_;
  test_helper::ScopedMount binderfs_mount_;
  fbl::unique_fd uevent_fd_;
};

TEST_F(BinderTest, NoUeventOnMount) { ASSERT_TRUE(NoUeventReceived()); }

TEST_F(BinderTest, SetContextMgrWithNull) {
  fbl::unique_fd binder = OpenBinder();
  ASSERT_TRUE(binder) << strerror(errno);

  EXPECT_THAT(ioctl(binder.get(), BINDER_SET_CONTEXT_MGR, 0), SyscallSucceeds());
}

TEST_F(BinderTest, InvalidCommandError) {
  fbl::unique_fd binder = OpenBinder();
  ASSERT_TRUE(binder) << strerror(errno);

  uint32_t writebuf[1];
  writebuf[0] = -1;
  struct binder_write_read bwr = {};
  bwr.write_buffer = (binder_uintptr_t)writebuf;
  bwr.write_size = sizeof(uint32_t);
  bwr.write_consumed = 0;

  ASSERT_THAT(ioctl(binder.get(), BINDER_WRITE_READ, &bwr), SyscallFailsWithErrno(EINVAL));

  // The failing command is not consumed.
  EXPECT_EQ(bwr.write_consumed, size_t(0));
}

TEST_F(BinderTest, ValidThenInvalidCommand) {
  fbl::unique_fd binder = OpenBinder();
  ASSERT_TRUE(binder) << strerror(errno);

  uint32_t writebuf[2];
  writebuf[0] = BC_ENTER_LOOPER;
  writebuf[1] = -1;
  struct binder_write_read bwr = {};
  bwr.write_buffer = (binder_uintptr_t)writebuf;
  bwr.write_size = 2 * sizeof(uint32_t);
  bwr.write_consumed = 0;

  ASSERT_THAT(ioctl(binder.get(), BINDER_WRITE_READ, &bwr), SyscallFailsWithErrno(EINVAL));

  // The first command is consumed.
  EXPECT_EQ(bwr.write_consumed, sizeof(uint32_t));
}

TEST_F(BinderTest, IgnoreAlreadyConsumed) {
  fbl::unique_fd binder = OpenBinder();
  ASSERT_TRUE(binder) << strerror(errno);

  uint32_t writebuf[2];
  writebuf[0] = -1;
  writebuf[1] = BC_ENTER_LOOPER;
  struct binder_write_read bwr = {};
  bwr.write_buffer = (binder_uintptr_t)writebuf;
  bwr.write_size = 2 * sizeof(uint32_t);
  bwr.write_consumed = sizeof(uint32_t);

  ASSERT_THAT(ioctl(binder.get(), BINDER_WRITE_READ, &bwr), SyscallSucceeds());

  EXPECT_EQ(bwr.write_consumed, 2 * sizeof(uint32_t));
  EXPECT_EQ(bwr.write_size, 2 * sizeof(uint32_t));

  // We can reuse the structure for the next write, no command will be executed.
  ASSERT_THAT(ioctl(binder.get(), BINDER_WRITE_READ, &bwr), SyscallSucceeds());
}

TEST_F(BinderTest, BinderControl) {
  fbl::unique_fd binder_control = OpenBinderControl();
  ASSERT_TRUE(binder_control) << strerror(errno);

  struct binderfs_device new_device = {};
  std::string kBinderName = "binder-test";
  std::ranges::copy(kBinderName, new_device.name);
  EXPECT_THAT(ioctl(binder_control.get(), BINDER_CTL_ADD, &new_device), SyscallSucceeds());

  // The ioctl set the correct major and minor numbers.
  struct stat sb = {};
  EXPECT_THAT(stat(TestPath("binderfs/binder-test").c_str(), &sb), SyscallSucceeds());
  EXPECT_EQ(sb.st_mode, S_IFCHR | 0o600u);
  EXPECT_EQ(major(sb.st_rdev), new_device.major);
  EXPECT_EQ(minor(sb.st_rdev), new_device.minor);

  // The result is a usable binder device.
  fbl::unique_fd binder =
      fbl::unique_fd(open(TestPath("binderfs/binder-test").c_str(), O_RDWR | O_CLOEXEC));
  ASSERT_TRUE(binder) << strerror(errno);
  struct binder_version version = {};
  EXPECT_THAT(ioctl(binder.get(), BINDER_VERSION, &version), SyscallSucceeds());

  EXPECT_TRUE(NoUeventReceived());
  // sysfs has entries for usual devices (1:3 is /dev/null)
  EXPECT_THAT(access(TestPath("sys/dev/char/1:3/").c_str(), F_OK), SyscallSucceeds());
  // It doesn't have an entry for our new binder device.
  EXPECT_THAT(
      access(std::format("{}/{}:{}", TestPath("sys/dev/char"), new_device.major, new_device.minor)
                 .c_str(),
             F_OK),
      SyscallFailsWithErrno(ENOENT));
  // It doesn't have an entry for binder-control.
  EXPECT_THAT(fstat(binder_control.get(), &sb), SyscallSucceeds());
  EXPECT_THAT(
      access(std::format("{}/{}:{}", TestPath("sys/dev/char"), major(sb.st_rdev), minor(sb.st_rdev))
                 .c_str(),
             F_OK),
      SyscallFailsWithErrno(ENOENT));
}

TEST_F(BinderTest, BinderControlExists) { ExpectBinderCtlAddFails("binder", EEXIST); }

TEST_F(BinderTest, BinderControlInvalidPathDot) { ExpectBinderCtlAddFails(".", EACCES); }

TEST_F(BinderTest, BinderControlInvalidPathDotDot) { ExpectBinderCtlAddFails("..", EACCES); }

TEST_F(BinderTest, BinderControlInvalidPathEmpty) { ExpectBinderCtlAddFails("", EACCES); }

TEST_F(BinderTest, BinderControlInvalidPathReserved) {
  ExpectBinderCtlAddFails("binder-control", EEXIST);
}

TEST_F(BinderTest, BinderControlInvalidPathSlash) { ExpectBinderCtlAddFails("my/binder", EACCES); }

// This test verifies that sending a file descriptor to a process that is in the middle of exiting
// does not crash the kernel or return a protocol error. Instead, it should fail gracefully,
// eventually returning BR_DEAD_REPLY or BR_FAILED_REPLY.
TEST_F(BinderTest, SendFdToExitingProcess) {
  using namespace starnix_binder;

  auto manager_ready = test_helper::MakeRendezvous();
  pid_t manager_pid = 0;

  // Spawn the manager using the framework helper.
  auto manager = ManagerProcess(
      TestPath("binderfs"),
      [&](test_helper::ForkHelper& fork_helper, fit::closure manager_behavior) {
        manager_pid = fork_helper.RunInForkedProcess(std::move(manager_behavior));
        return manager_pid;
      },
      std::move(manager_ready.poker));

  manager_ready.holder.hold();

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  // Prepare transaction with FD.
  fbl::unique_fd fd_to_send(SAFE_SYSCALL(open("/dev/null", O_RDONLY)));
  FdTransaction fd_transaction(0, kServiceSendFd, fd_to_send.get());
  const auto& write_buffer = fd_transaction.write_buffer;

  // Spawn a background thread that continuously sends the transaction with the FD to the manager.
  // The transaction is two-way and the manager does not reply, so the thread will block in ioctl()
  // until the manager process is killed.
  auto send_started = test_helper::MakeRendezvous();
  std::atomic<int> ioctl_errno(0);
  std::atomic<bool> got_error(false);
  std::atomic<bool> got_dead_or_failed_reply(false);
  std::thread send_thread([&, send_started = std::move(send_started.poker)]() mutable {
    bool starting = true;
    while (true) {
      struct binder_write_read bwr = {};
      bwr.write_buffer = (binder_uintptr_t)&write_buffer;
      bwr.write_size = sizeof(write_buffer);
      bwr.write_consumed = 0;

      uint32_t read_buf[32] = {};
      bwr.read_buffer = (binder_uintptr_t)read_buf;
      bwr.read_size = sizeof(read_buf);
      bwr.read_consumed = 0;

      // Wait to poke send_started until we are about to enter ioctl().
      if (starting) {
        starting = false;
        send_started.poke();
      }
      if (ioctl(binder.get(), BINDER_WRITE_READ, &bwr) < 0) {
        ioctl_errno = errno;
        break;
      }

      ParsedMessage pm = ParseMessage((binder_uintptr_t)read_buf, bwr.read_consumed);
      for (auto cmd : pm.returns_) {
        if (cmd == BR_ERROR) {
          got_error = true;
          return;
        }
        if (cmd == BR_DEAD_REPLY || cmd == BR_FAILED_REPLY) {
          got_dead_or_failed_reply = true;
          return;
        }
      }
    }
  });

  send_started.holder.hold();

  // Kill the manager and wait for the send thread to finish.
  manager.call();
  send_thread.join();

  // We expect the transactions to fail with BR_DEAD_REPLY or BR_FAILED_REPLY after the child died.
  EXPECT_FALSE(got_error.load());
  EXPECT_TRUE(got_dead_or_failed_reply.load());
  EXPECT_THAT(ioctl_errno.load(), SyscallSucceedsWithValue(0));
}

// Linux's binder driver rejects mmap with PROT_WRITE and clears VM_MAYWRITE to
// prevent mprotect from adding write permission. Verify Starnix matches this
// behavior.
TEST_F(BinderTest, MmapRejectsProtWrite) {
  using namespace starnix_binder;
  fbl::unique_fd binder = OpenBinder();
  ASSERT_TRUE(binder) << strerror(errno);

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, kBinderMMapSize, PROT_READ | PROT_WRITE,
                                               MAP_PRIVATE, binder.get(), 0);
  ASSERT_TRUE(mapping.is_error()) << "mmap with PROT_WRITE should fail with EPERM";
  EXPECT_EQ(mapping.error_value(), EPERM) << strerror(mapping.error_value());
}

TEST_F(BinderTest, MprotectCannotAddWriteToBinder) {
  using namespace starnix_binder;
  fbl::unique_fd binder = OpenBinder();
  ASSERT_TRUE(binder) << strerror(errno);

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, kBinderMMapSize, PROT_READ, MAP_PRIVATE,
                                               binder.get(), 0);
  ASSERT_TRUE(mapping.is_ok()) << mapping.error_value();

  std::string smaps;
  ASSERT_TRUE(files::ReadFileToString("/proc/self/smaps", &smaps));
  auto binder_smaps =
      test_helper::find_memory_mapping_ext(reinterpret_cast<uintptr_t>(mapping->mapping()), smaps);
  ASSERT_NE(binder_smaps, std::nullopt);
  EXPECT_FALSE(binder_smaps->ContainsFlag("mw"));

  EXPECT_THAT(mprotect(mapping->mapping(), kBinderMMapSize, PROT_READ | PROT_WRITE),
              SyscallFailsWithErrno(EACCES))
      << "mprotect should not be able to add PROT_WRITE to a binder mapping";

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  fork_helper.KillChildrenOnDestroy();
  void* target_addr = mapping->mapping();
  pid_t child_pid = fork_helper.RunInForkedProcess([&] {
    fbl::unique_fd child_binder(open(TestPath("binderfs/binder").c_str(), O_RDWR | O_CLOEXEC));
    ASSERT_TRUE(child_binder) << strerror(errno);
    auto child_map = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        target_addr, kBinderMMapSize, PROT_READ, MAP_PRIVATE | MAP_FIXED, child_binder.get(), 0));
    SAFE_SYSCALL(ptrace(PTRACE_TRACEME, 0, nullptr, nullptr));
    raise(SIGSTOP);
    _exit(0);
  });
  ASSERT_GT(child_pid, 0);
  int status = 0;
  SAFE_SYSCALL(waitpid(child_pid, &status, 0));
  ASSERT_TRUE(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP) << std::hex << status;
  EXPECT_THAT(ptrace(PTRACE_POKEDATA, child_pid, target_addr, 0xBB), SyscallFailsWithErrno(EIO));
  EXPECT_TRUE(fork_helper.KillChildren());
}

TEST_F(BinderTest, ForkDropsBinderMapping) {
  using namespace starnix_binder;
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  fbl::unique_fd binder =
      fbl::unique_fd(open(TestPath("binderfs/binder").c_str(), O_RDWR | O_CLOEXEC));
  ASSERT_TRUE(binder) << strerror(errno);

  auto mapping = test_helper::ScopedMMap::MMap(nullptr, kBinderMMapSize, PROT_READ, MAP_PRIVATE,
                                               binder.get(), 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  // Confirm the binder VMA is present in the parent without faulting an unallocated binder page
  // (which delivers SIGBUS on demand-paged Linux binder VMAs).
  EXPECT_THAT(reinterpret_cast<intptr_t>(mmap(mapping->mapping(), page_size, PROT_NONE,
                                              MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                                              /* fd = */ -1, /* offset = */ 0)),
              SyscallFailsWithErrno(EEXIST));

  // TestThatAccessSegfaults forks a child process and verifies that reading the address raises
  // SIGSEGV in the child.
  EXPECT_TRUE(
      test_helper::TestThatAccessSegfaults(mapping->mapping(), test_helper::AccessType::Read));

  // Verify the entire binder range is unmapped in a forked child and remains mapped in parent.
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    EXPECT_THAT(
        test_helper::ScopedMMap::MMap(mapping->mapping(), kBinderMMapSize, PROT_READ,
                                      MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0),
        SyscallResultIsOk());
  });
  ASSERT_TRUE(helper.WaitForChildren());
  EXPECT_THAT(reinterpret_cast<intptr_t>(mmap(mapping->mapping(), page_size, PROT_NONE,
                                              MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                                              /* fd = */ -1, /* offset = */ 0)),
              SyscallFailsWithErrno(EEXIST));
}

TEST_F(BinderTest, MremapCannotExpandBinderMapping) {
  using namespace starnix_binder;
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  fbl::unique_fd binder =
      fbl::unique_fd(open(TestPath("binderfs/binder").c_str(), O_RDWR | O_CLOEXEC));
  ASSERT_TRUE(binder) << strerror(errno);

  auto mapping =
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_PRIVATE, binder.get(), 0);
  ASSERT_THAT(mapping, SyscallResultIsOk());

  EXPECT_THAT(reinterpret_cast<intptr_t>(
                  mremap(mapping->mapping(), page_size, 2 * page_size, MREMAP_MAYMOVE)),
              SyscallFailsWithErrno(EFAULT));
}

// In Linux Binder, binder objects are uniquely identified by the userspace pointer (ptr).
// If userspace sends a binder object with an address that is already registered with a
// different cookie, the driver detects a cookie mismatch and fails the transaction with
// BR_FAILED_REPLY.
TEST_F(BinderTest, BinderObjectCookieMismatch) {
  using namespace starnix_binder;

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  fork_helper.KillChildrenOnDestroy();

  pid_t receiver_pid =
      ForkContextManager(fork_helper, TestPath("binderfs"), [](const fbl::unique_fd& binder_fd) {
        while (true) {
          std::array<uint32_t, 32> read_buffer = {};
          struct binder_write_read write_read = {
              .read_size = sizeof(read_buffer),
              .read_consumed = 0,
              .read_buffer = (binder_uintptr_t)read_buffer.data(),
          };
          if (ioctl(binder_fd.get(), BINDER_WRITE_READ, &write_read) < 0) {
            break;
          }
        }
      });
  ASSERT_GT(receiver_pid, 0);

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  uintptr_t binder_ptr = 0x12345000;
  uintptr_t cookie1 = 0xaaaa0000;
  uintptr_t cookie2 = 0xbbbb0000;

  auto send_binder_object = [&](uintptr_t ptr, uintptr_t cookie) {
    struct flat_binder_object obj = {
        .hdr = {.type = BINDER_TYPE_BINDER},
        .flags = 0x7f | FLAT_BINDER_FLAG_ACCEPTS_FDS,
        .binder = ptr,
        .cookie = cookie,
    };
    binder_size_t offset = 0;
    TransactionWriteBuffer write_buffer = {
        .command = BC_TRANSACTION,
        .data = TransactionDataWithObject(kServiceManagerHandle, TF_ONE_WAY, &obj, &offset),
    };
    return WriteRead(binder, &write_buffer, sizeof(write_buffer));
  };

  // 1. Send first transaction with (binder_ptr, cookie1) to the receiver.
  BinderReadResult pm1 = send_binder_object(binder_ptr, cookie1);

  // When a new binder object is registered, the driver informs userspace that a reference
  // was acquired (BR_ACQUIRE), followed by transaction completion (BR_TRANSACTION_COMPLETE).
  if (!pm1.Contains(BR_TRANSACTION_COMPLETE)) {
    EXPECT_TRUE(pm1.Contains(BR_ACQUIRE));
    pm1 = ReadUntil(binder, std::move(pm1), BR_TRANSACTION_COMPLETE);
  }
  EXPECT_TRUE(pm1.Contains(BR_TRANSACTION_COMPLETE));
  EXPECT_FALSE(pm1.Contains(BR_FAILED_REPLY));

  // 2. Send second transaction with the SAME binder_ptr, but DIFFERENT cookie2.
  // This must fail with BR_FAILED_REPLY due to cookie mismatch.
  BinderReadResult pm2 = send_binder_object(binder_ptr, cookie2);
  EXPECT_TRUE(pm2.Contains(BR_FAILED_REPLY));
  EXPECT_FALSE(pm2.Contains(BR_TRANSACTION_COMPLETE));

  // 3. Send third transaction with the SAME binder_ptr and matching cookie1.
  // This should succeed.
  BinderReadResult pm3 = send_binder_object(binder_ptr, cookie1);
  EXPECT_TRUE(pm3.Contains(BR_TRANSACTION_COMPLETE));
  EXPECT_FALSE(pm3.Contains(BR_FAILED_REPLY));
}

// Only the process that opened a binder FD may mmap it, regardless of whether the mapping is
// private or shared.
TEST_F(BinderTest, CrossProcessMmapFails) {
  using namespace starnix_binder;
  for (int flags : {MAP_PRIVATE, MAP_SHARED}) {
    SCOPED_TRACE(flags == MAP_PRIVATE ? "MAP_PRIVATE" : "MAP_SHARED");

    // Each binder FD can only be mapped once, so open a new one for each mapping type.
    fbl::unique_fd binder = OpenBinder();
    ASSERT_TRUE(binder) << strerror(errno);

    test_helper::ForkHelper helper;
    helper.RunInForkedProcess([&] {
      // Mapping a binder FD from a process other than the one that opened it must fail with
      // EINVAL.
      EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, kBinderMMapSize, PROT_READ, flags,
                                                binder.get(), 0),
                  SyscallResultIsErrno(EINVAL));
    });
    ASSERT_TRUE(helper.WaitForChildren());

    // The process that originally opened the binder FD can still mmap it.
    EXPECT_THAT(
        test_helper::ScopedMMap::MMap(nullptr, kBinderMMapSize, PROT_READ, flags, binder.get(), 0),
        SyscallResultIsOk());
  }
}

// Non-thread ioctls such as BINDER_VERSION are permitted from processes other than the one that
// opened the binder FD, including on an unmapped FD inherited across fork().
TEST_F(BinderTest, CrossProcessIoctlSucceeds) {
  fbl::unique_fd binder = OpenBinder();
  ASSERT_TRUE(binder) << strerror(errno);

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    struct binder_version version = {};
    EXPECT_THAT(ioctl(binder.get(), BINDER_VERSION, &version), SyscallSucceeds());
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// Matching modern Linux `rust_binder` semantics, thread-bound binder ioctls on an inherited binder
// FD fail with EINVAL from a forked child without disrupting the owning process's binder
// connection.
TEST_F(BinderTest, CrossProcessThreadBoundIoctlsFail) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(7, 4)) {
    GTEST_SKIP() << "Requires rust_binder cross-process FD ownership semantics.";
  }

  auto binder_and_map = starnix_binder::OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());

  test_helper::ForkHelper child_helper;
  child_helper.RunInForkedProcess([&] {
    starnix_binder::EnterLooperWriteBuffer enter_looper = {};
    struct binder_write_read write_only = {
        .write_size = sizeof(enter_looper),
        .write_consumed = 0,
        .write_buffer = reinterpret_cast<binder_uintptr_t>(&enter_looper),
        .read_size = 0,
        .read_consumed = 0,
        .read_buffer = 0,
    };
    ASSERT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_WRITE_READ, &write_only),
                SyscallFailsWithErrno(EINVAL));

    std::array<uint32_t, 32> read_buffer = {};
    struct binder_write_read read_only = {
        .read_size = sizeof(read_buffer),
        .read_consumed = 0,
        .read_buffer = reinterpret_cast<binder_uintptr_t>(read_buffer.data()),
    };
    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_WRITE_READ, &read_only),
                SyscallFailsWithErrno(EINVAL));

    starnix_binder::BinderExtendedError ee = {};
    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), starnix_binder::kBinderGetExtendedError, &ee),
                SyscallFailsWithErrno(EINVAL));

    uint32_t max_threads = 4;
    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_SET_MAX_THREADS, &max_threads),
                SyscallFailsWithErrno(EINVAL));

    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_THREAD_EXIT, 0),
                SyscallFailsWithErrno(EINVAL));

    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_SET_CONTEXT_MGR, 0),
                SyscallFailsWithErrno(EINVAL));

    struct flat_binder_object ctx_mgr_obj = {};
    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_SET_CONTEXT_MGR_EXT, &ctx_mgr_obj),
                SyscallFailsWithErrno(EINVAL));

    uint32_t enable_spam_detection = 1;
    EXPECT_THAT(
        ioctl(binder_and_map.fd_.get(), kBinderEnableOnewaySpamDetection, &enable_spam_detection),
        SyscallFailsWithErrno(EINVAL));
  });
  ASSERT_TRUE(child_helper.WaitForChildren());

  // The child's failed ioctls must not have set a context manager or corrupted the parent's
  // connection: parent ioctls and a newly registered context manager continue working normally.
  uint32_t max_threads = 4;
  EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_SET_MAX_THREADS, &max_threads),
              SyscallSucceeds());
  starnix_binder::BinderExtendedError ee = {};
  EXPECT_THAT(ioctl(binder_and_map.fd_.get(), starnix_binder::kBinderGetExtendedError, &ee),
              SyscallSucceeds());
  EXPECT_EQ(ee.command, static_cast<__u32>(BR_OK));
  ExpectTwoWayTransactionWithContextManager(binder_and_map.fd_);
}

// Non-thread binder ioctls remain allowed cross-process without registering a foreign thread or
// disrupting the owning process's binder connection.
TEST_F(BinderTest, CrossProcessNonThreadIoctlsSucceed) {
  auto binder_and_map = starnix_binder::OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const uint32_t parent_pid = static_cast<uint32_t>(getpid());

  test_helper::ForkHelper child_helper;
  child_helper.RunInForkedProcess([&] {
    struct binder_version version = {};
    ASSERT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_VERSION, &version), SyscallSucceeds());
    EXPECT_EQ(version.protocol_version, BINDER_CURRENT_PROTOCOL_VERSION);

    struct binder_frozen_status_info frozen_info = {.pid = parent_pid};
    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_GET_FROZEN_INFO, &frozen_info),
                SyscallSucceeds());

    struct binder_freeze_info freeze = {.pid = parent_pid, .enable = 1, .timeout_ms = 0};
    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_FREEZE, &freeze), SyscallSucceeds());

    struct binder_freeze_info thaw = {.pid = parent_pid, .enable = 0, .timeout_ms = 0};
    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_FREEZE, &thaw), SyscallSucceeds());

    // BINDER_GET_NODE_INFO_FOR_REF runs before thread lookup and reaches the context-manager
    // authorization check (EPERM) rather than failing with EINVAL.
    struct binder_node_info_for_ref node_info = {.handle = 1};
    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_GET_NODE_INFO_FOR_REF, &node_info),
                SyscallFailsWithErrno(EPERM));

    // TODO(https://fxbug.dev/322874232): Expect success unconditionally once Starnix implements
    // BINDER_GET_NODE_DEBUG_INFO.
    struct binder_node_debug_info debug_info = {};
    EXPECT_THAT(ioctl(binder_and_map.fd_.get(), BINDER_GET_NODE_DEBUG_INFO, &debug_info),
                SyscallSucceedsOrFailsWithErrno(!test_helper::IsStarnix(), EOPNOTSUPP));
  });
  ASSERT_TRUE(child_helper.WaitForChildren());

  ExpectTwoWayTransactionWithContextManager(binder_and_map.fd_);
}

// Matching modern Linux `rust_binder` semantics, poll() and epoll on an inherited binder FD in a
// forked child report POLLERR / EPOLLERR without POLLIN or POLLOUT and without affecting the
// owning process's binder connection.
TEST_F(BinderTest, CrossProcessPollAndEpollReportErr) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(7, 4)) {
    GTEST_SKIP() << "Requires rust_binder cross-process FD ownership semantics.";
  }

  auto binder_and_map = starnix_binder::OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());

  test_helper::ForkHelper child_helper;
  child_helper.RunInForkedProcess([&] {
    struct pollfd pfd = {
        .fd = binder_and_map.fd_.get(),
        .events = POLLIN | POLLOUT,
        .revents = 0,
    };
    ASSERT_THAT(HANDLE_EINTR(poll(&pfd, 1, 0)), SyscallSucceedsWithValue(1));
    EXPECT_EQ(pfd.revents, POLLERR);

    fbl::unique_fd epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_TRUE(epfd) << strerror(errno);
    struct epoll_event ev = {
        .events = EPOLLIN | EPOLLOUT,
        .data = {.fd = binder_and_map.fd_.get()},
    };
    ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_ADD, binder_and_map.fd_.get(), &ev),
                SyscallSucceeds());
    struct epoll_event out = {};
    ASSERT_THAT(HANDLE_EINTR(epoll_wait(epfd.get(), &out, 1, 0)), SyscallSucceedsWithValue(1));
    EXPECT_EQ(out.events, static_cast<uint32_t>(EPOLLERR));
    EXPECT_EQ(out.data.fd, binder_and_map.fd_.get());

    // Switch to edge-triggered mode: the first wait reports the current EPOLLERR state, and a
    // second wait must return 0 (no synchronous POLLERR re-fire during wait registration).
    ev.events = EPOLLIN | EPOLLOUT | EPOLLET;
    ASSERT_THAT(epoll_ctl(epfd.get(), EPOLL_CTL_MOD, binder_and_map.fd_.get(), &ev),
                SyscallSucceeds());
    out = {};
    ASSERT_THAT(HANDLE_EINTR(epoll_wait(epfd.get(), &out, 1, 0)), SyscallSucceedsWithValue(1));
    EXPECT_EQ(out.events, static_cast<uint32_t>(EPOLLERR));
    EXPECT_EQ(out.data.fd, binder_and_map.fd_.get());
    EXPECT_THAT(HANDLE_EINTR(epoll_wait(epfd.get(), &out, 1, 0)), SyscallSucceedsWithValue(0));
  });
  ASSERT_TRUE(child_helper.WaitForChildren());

  // The owning process's own poll() and epoll raise no POLLERR / EPOLLERR (no events ready for
  // POLLIN / EPOLLIN), and transactions continue working normally.
  struct pollfd parent_pfd = {
      .fd = binder_and_map.fd_.get(),
      .events = POLLIN,
      .revents = 0,
  };
  ASSERT_THAT(HANDLE_EINTR(poll(&parent_pfd, 1, 0)), SyscallSucceedsWithValue(0));
  EXPECT_EQ(parent_pfd.revents, 0);

  fbl::unique_fd parent_epfd(epoll_create1(EPOLL_CLOEXEC));
  ASSERT_TRUE(parent_epfd) << strerror(errno);
  struct epoll_event parent_ev = {
      .events = EPOLLIN,
      .data = {.fd = binder_and_map.fd_.get()},
  };
  ASSERT_THAT(epoll_ctl(parent_epfd.get(), EPOLL_CTL_ADD, binder_and_map.fd_.get(), &parent_ev),
              SyscallSucceeds());
  struct epoll_event parent_out = {};
  ASSERT_THAT(HANDLE_EINTR(epoll_wait(parent_epfd.get(), &parent_out, 1, 0)),
              SyscallSucceedsWithValue(0));

  ExpectTwoWayTransactionWithContextManager(binder_and_map.fd_);
}

// A single write/read of a two-way transaction returns both its BR_TRANSACTION_COMPLETE and its
// BR_REPLY. The BR_TRANSACTION_COMPLETE of the reply is returned on its own.
TEST_F(BinderTest, TwoWayTransactionCompleteIsReadWithReply) {
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  ForkContextManager(fork_helper, TestPath("binderfs"), [](const fbl::unique_fd& binder) {
    ASSERT_TRUE(ReadUntil(binder, BR_TRANSACTION).Contains(BR_TRANSACTION));
    EXPECT_THAT(SendEmptyReply(binder).commands, testing::ElementsAre(BR_TRANSACTION_COMPLETE));
  });

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  EXPECT_THAT(SendTwoWayTransaction(binder_and_map.fd_, kServiceManagerHandle).commands,
              testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_REPLY));
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

// A single write/read of a two-way transaction returns both its BR_TRANSACTION_COMPLETE and its
// BR_DEAD_REPLY, if the recipient exits without replying.
TEST_F(BinderTest, TwoWayTransactionCompleteIsReadWithDeadReply) {
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  // The context manager exits as soon as it has received the transaction.
  ForkContextManager(fork_helper, TestPath("binderfs"), [](const fbl::unique_fd& binder) {
    EXPECT_TRUE(ReadUntil(binder, BR_TRANSACTION).Contains(BR_TRANSACTION));
  });

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  EXPECT_THAT(SendTwoWayTransaction(binder_and_map.fd_, kServiceManagerHandle).commands,
              testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_DEAD_REPLY));
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

// When a thread replies to a transaction nested in its own two-way transaction (A -> B -> A), the
// BR_TRANSACTION_COMPLETE of its reply is returned on its own: the read does not wait for the
// reply to its own transaction.
TEST_F(BinderTest, TransactionCompleteForNestedReplyIsReadAlone) {
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  // Signaled by A once its reply to the nested transaction has returned.
  auto nested_reply_sent = test_helper::MakeRendezvous();

  // B, the context manager.
  ForkContextManager(fork_helper, TestPath("binderfs"), [&](const fbl::unique_fd& binder) {
    nested_reply_sent.poker = {};
    // Receive A's transaction, which carries a binder object owned by A.
    BinderReadResult result = ReadUntil(binder, BR_TRANSACTION);
    ASSERT_EQ(result.transactions.size(), 1u);
    const binder_transaction_data& transaction = result.transactions[0];
    ASSERT_EQ(transaction.offsets_size, sizeof(binder_size_t));
    binder_size_t offset;
    memcpy(&offset, (const void*)transaction.data.ptr.offsets, sizeof(offset));
    flat_binder_object object;
    memcpy(&object, (const void*)(transaction.data.ptr.buffer + offset), sizeof(object));
    ASSERT_EQ(object.hdr.type, BINDER_TYPE_HANDLE);

    // Send a transaction to A's object. It is nested in A's transaction, so A's thread receives it.
    EXPECT_TRUE(ReadUntil(binder, SendTwoWayTransaction(binder, object.handle), BR_REPLY)
                    .Contains(BR_REPLY));

    // Only reply to A's transaction once A's reply to the nested transaction has returned. If that
    // reply waited for this one, the wait times out instead of deadlocking, and A reads both.
    EXPECT_TRUE(nested_reply_sent.holder.hold(std::chrono::seconds(10)));
    SendEmptyReply(binder);
  });
  nested_reply_sent.holder = {};

  // A.
  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  // Send a transaction carrying a binder object owned by A to B, and receive B's nested
  // transaction.
  const flat_binder_object object = kLocalObject;
  const binder_size_t offset = 0;
  const TransactionWriteBuffer transaction = {
      .command = BC_TRANSACTION,
      .data = TransactionDataWithObject(kServiceManagerHandle, 0, &object, &offset),
  };
  ASSERT_TRUE(
      ReadUntil(binder, WriteRead(binder, &transaction, sizeof(transaction)), BR_TRANSACTION)
          .Contains(BR_TRANSACTION));

  // Reply to the nested transaction. Only its BR_TRANSACTION_COMPLETE is returned, even though A's
  // own transaction is still waiting for its reply.
  BinderReadResult result = SendEmptyReply(binder);
  EXPECT_THAT(result.commands, testing::ElementsAre(BR_TRANSACTION_COMPLETE));

  // Let B reply to A's transaction.
  nested_reply_sent.poker.poke();
  EXPECT_TRUE(ReadUntil(binder, std::move(result), BR_REPLY).Contains(BR_REPLY));
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

// The BR_TRANSACTION_COMPLETE of a two-way transaction is not lost when the same read also returns
// a refcount command queued after it.
TEST_F(BinderTest, TwoWayTransactionCompleteIsNotOverwrittenByRefcountCommand) {
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  // Signaled once the first read has returned.
  auto first_read_done = test_helper::MakeRendezvous();
  ForkContextManager(fork_helper, TestPath("binderfs"), [&](const fbl::unique_fd& binder) {
    first_read_done.poker = {};
    ASSERT_TRUE(ReadUntil(binder, BR_TRANSACTION).Contains(BR_TRANSACTION));
    // Only reply once the first read has returned, so that it cannot return the reply. If that read
    // waited for this reply, the wait times out instead of deadlocking.
    EXPECT_TRUE(first_read_done.holder.hold(std::chrono::seconds(10)));
    SendEmptyReply(binder);
  });
  first_read_done.holder = {};

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  // With a single write, send a two-way transaction, and then a oneway transaction carrying a
  // binder object sent for the first time. The BR_ACQUIRE for the object is queued after the
  // BR_TRANSACTION_COMPLETE of the two-way transaction.
  const flat_binder_object object = kLocalObject;
  const binder_size_t offset = 0;
  const struct __attribute__((packed)) {
    TransactionWriteBuffer two_way;
    TransactionWriteBuffer oneway;
  } write_buffer = {
      .two_way = {.command = BC_TRANSACTION, .data = {.target = {.handle = kServiceManagerHandle}}},
      .oneway = {
          .command = BC_TRANSACTION,
          .data = TransactionDataWithObject(kServiceManagerHandle, TF_ONE_WAY, &object, &offset)},
  };
  BinderReadResult result = WriteRead(binder, &write_buffer, sizeof(write_buffer));
  first_read_done.poker.poke();
  result = ReadUntil(binder, std::move(result), BR_REPLY);

  // Each transaction has its BR_TRANSACTION_COMPLETE.
  EXPECT_EQ(std::ranges::count(result.commands, BR_TRANSACTION_COMPLETE), 2);
  EXPECT_TRUE(result.Contains(BR_ACQUIRE));
  EXPECT_TRUE(result.Contains(BR_REPLY));
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

// If the sender of a two-way transaction has exited, the reply cannot be delivered, but the replier
// still only receives the BR_TRANSACTION_COMPLETE of its reply. libbinder may defer writing a
// BC_REPLY until its looper reads the next command, and aborts if it receives a failure instead.
TEST_F(BinderTest, ReplyToExitedSenderIsCompleted) {
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  // Signaled by the context manager once it has received the transaction.
  auto transaction_received = test_helper::MakeRendezvous();
  // Signaled once the sender of the transaction has exited.
  auto sender_exited = test_helper::MakeRendezvous();

  ForkContextManager(fork_helper, TestPath("binderfs"), [&](const fbl::unique_fd& binder) {
    transaction_received.holder = {};
    sender_exited.poker = {};
    ASSERT_TRUE(ReadUntil(binder, BR_TRANSACTION).Contains(BR_TRANSACTION));
    transaction_received.poker.poke();
    sender_exited.holder.hold();
    EXPECT_THAT(SendEmptyReply(binder).commands, testing::ElementsAre(BR_TRANSACTION_COMPLETE));
  });
  transaction_received.poker = {};
  sender_exited.holder = {};

  // The sender sends a two-way transaction to the context manager, and exits once the context
  // manager has received it, without waiting for the reply.
  pid_t sender_pid = fork_helper.RunInForkedProcess([&] {
    sender_exited.poker = {};
    auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
    ASSERT_TRUE(binder_and_map.fd_);
    ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
    const TransactionWriteBuffer transaction = {
        .command = BC_TRANSACTION,
        .data = {.target = {.handle = kServiceManagerHandle}},
    };
    Write(binder_and_map.fd_, &transaction, sizeof(transaction));
    transaction_received.holder.hold();
  });
  transaction_received.holder = {};
  EXPECT_TRUE(fork_helper.WaitForChild(sender_pid).determined_result);

  // Let the context manager reply.
  sender_exited.poker.poke();
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BinderTest, FreezeWaitsForPendingTransactions) {
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  auto oneway_received = test_helper::MakeRendezvous();
  auto allow_oneway_free = test_helper::MakeRendezvous();
  auto txn1_buffer_freed = test_helper::MakeRendezvous();
  auto allow_reply_1 = test_helper::MakeRendezvous();
  auto txn2_buffer_freed = test_helper::MakeRendezvous();
  auto allow_reply_2 = test_helper::MakeRendezvous();
  auto done = test_helper::MakeRendezvous();

  pid_t manager_pid =
      ForkContextManager(fork_helper, TestPath("binderfs"), [&](const fbl::unique_fd& binder) {
        oneway_received.holder = {};
        allow_oneway_free.poker = {};
        txn1_buffer_freed.holder = {};
        allow_reply_1.poker = {};
        txn2_buffer_freed.holder = {};
        allow_reply_2.poker = {};
        done.poker = {};

        // Phase 1: Receive the first of two oneway transactions and hold its buffer before
        // BC_FREE_BUFFER so the second oneway transaction remains queued and unread.
        BinderReadResult oneway1 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_EQ(oneway1.transactions.size(), 1u);
        oneway_received.poker.poke();

        allow_oneway_free.holder.hold();
        FreeBinderBuffer(binder, oneway1.transactions[0].data.ptr.buffer);

        BinderReadResult oneway2 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_EQ(oneway2.transactions.size(), 1u);
        FreeBinderBuffer(binder, oneway2.transactions[0].data.ptr.buffer);

        // Phase 2: Receive a two-way transaction, free its buffer first via a standalone
        // BC_FREE_BUFFER while keeping the transaction on the thread stack, then wait before
        // sending BC_REPLY in a separate WriteRead call.
        BinderReadResult txn1 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_EQ(txn1.transactions.size(), 1u);
        FreeBinderBuffer(binder, txn1.transactions[0].data.ptr.buffer);
        txn1_buffer_freed.poker.poke();

        allow_reply_1.holder.hold();
        EXPECT_THAT(SendEmptyReply(binder).commands, testing::ElementsAre(BR_TRANSACTION_COMPLETE));

        // Phase 3: Receive a second two-way transaction (verifying EINTR rolled back the freeze),
        // free its buffer first, and reply when signaled.
        BinderReadResult txn2 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_EQ(txn2.transactions.size(), 1u);
        FreeBinderBuffer(binder, txn2.transactions[0].data.ptr.buffer);
        txn2_buffer_freed.poker.poke();

        allow_reply_2.holder.hold();
        EXPECT_THAT(SendEmptyReply(binder).commands, testing::ElementsAre(BR_TRANSACTION_COMPLETE));

        done.holder.hold();
        BinderReadResult oneway3 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_EQ(oneway3.transactions.size(), 1u);
        FreeBinderBuffer(binder, oneway3.transactions[0].data.ptr.buffer);
      });
  oneway_received.poker = {};
  allow_oneway_free.holder = {};
  txn1_buffer_freed.poker = {};
  allow_reply_1.holder = {};
  txn2_buffer_freed.poker = {};
  allow_reply_2.holder = {};
  done.holder = {};

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  // Phase 1: Send two oneway transactions so an unread buffer remains pending in
  // active_transactions while the context manager's thread transaction stack is empty.
  const TransactionWriteBuffer oneway_txn = {
      .command = BC_TRANSACTION,
      .data = {
          .target = {.handle = kServiceManagerHandle},
          .flags = TF_ONE_WAY,
      },
  };
  EXPECT_THAT(WriteRead(binder, &oneway_txn, sizeof(oneway_txn)).commands,
              testing::ElementsAre(BR_TRANSACTION_COMPLETE));
  EXPECT_THAT(WriteRead(binder, &oneway_txn, sizeof(oneway_txn)).commands,
              testing::ElementsAre(BR_TRANSACTION_COMPLETE));

  oneway_received.holder.hold();

  binder_frozen_status_info status = {.pid = static_cast<uint32_t>(manager_pid)};
  ASSERT_THAT(ioctl(binder.get(), BINDER_GET_FROZEN_INFO, &status), SyscallSucceeds());
  EXPECT_EQ(status.sync_recv, 2u);
  EXPECT_EQ(status.async_recv, 0u);

  std::thread delayed_oneway_free([&] {
    usleep(50'000);
    allow_oneway_free.poker.poke();
  });

  binder_freeze_info freeze_info = {
      .pid = static_cast<uint32_t>(manager_pid),
      .enable = 1,
      .timeout_ms = 2000,
  };
  ASSERT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallSucceeds());
  delayed_oneway_free.join();

  freeze_info.enable = 0;
  freeze_info.timeout_ms = 0;
  ASSERT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallSucceeds());

  // Phase 2: Start an in-flight two-way transaction where the receiver frees the buffer via
  // BC_FREE_BUFFER before sending BC_REPLY.
  std::thread client_thread_1([&] {
    BinderReadResult res =
        ReadUntil(binder, SendTwoWayTransaction(binder, kServiceManagerHandle), BR_REPLY);
    EXPECT_TRUE(res.Contains(BR_REPLY));
  });

  txn1_buffer_freed.holder.hold();

  // Even after BC_FREE_BUFFER, while the two-way transaction is still on the receiver's thread
  // stack, BINDER_GET_FROZEN_INFO reports bit 1 of sync_recv set on both receiver and sender.
  status = {.pid = static_cast<uint32_t>(manager_pid)};
  ASSERT_THAT(ioctl(binder.get(), BINDER_GET_FROZEN_INFO, &status), SyscallSucceeds());
  EXPECT_EQ(status.sync_recv, 2u);
  EXPECT_EQ(status.async_recv, 0u);

  binder_frozen_status_info client_status = {.pid = static_cast<uint32_t>(getpid())};
  ASSERT_THAT(ioctl(binder.get(), BINDER_GET_FROZEN_INFO, &client_status), SyscallSucceeds());
  EXPECT_EQ(client_status.sync_recv, 2u);
  EXPECT_EQ(client_status.async_recv, 0u);

  // Earlier validation checks (invalid enable value and non-existent binder PID) take precedence
  // over EAGAIN even while a transaction is pending.
  uint32_t nonexistent_pid = 0x7fffffff;
  {
    fbl::unique_fd pid_max_fd(open("/proc/sys/kernel/pid_max", O_RDONLY));
    char buf[32] = {};
    if (pid_max_fd.is_valid() && read(pid_max_fd.get(), buf, sizeof(buf) - 1) > 0) {
      unsigned long pid_max = strtoul(buf, nullptr, 10);
      if (pid_max > 0) {
        nonexistent_pid = static_cast<uint32_t>(pid_max + 1);
      }
    }
  }
  binder_frozen_status_info bad_status = {.pid = nonexistent_pid};
  EXPECT_THAT(ioctl(binder.get(), BINDER_GET_FROZEN_INFO, &bad_status),
              SyscallFailsWithErrno(EINVAL));

  binder_freeze_info bad_freeze = {
      .pid = static_cast<uint32_t>(manager_pid),
      .enable = 2,
      .timeout_ms = 0,
  };
  EXPECT_THAT(ioctl(binder.get(), BINDER_FREEZE, &bad_freeze), SyscallFailsWithErrno(EINVAL));

  bad_freeze.pid = nonexistent_pid;
  bad_freeze.enable = 1;
  EXPECT_THAT(ioctl(binder.get(), BINDER_FREEZE, &bad_freeze), SyscallFailsWithErrno(EINVAL));

  // Non-blocking freeze (timeout_ms == 0) and short-timeout freeze (timeout_ms == 20) still fail
  // with EAGAIN after BC_FREE_BUFFER because BC_REPLY has not been sent yet.
  freeze_info = {
      .pid = static_cast<uint32_t>(manager_pid),
      .enable = 1,
      .timeout_ms = 0,
  };
  EXPECT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallFailsWithErrno(EAGAIN));

  freeze_info.timeout_ms = 20;
  EXPECT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallFailsWithErrno(EAGAIN));

  // Interrupting a blocking BINDER_FREEZE with a signal fails with EINTR and rolls back the
  // freeze state.
  test_helper::ScopedSigAction scoped_sigusr1(SIGUSR1, +[](int) {});

  std::atomic<bool> freeze_returned{false};
  pthread_t main_thread = pthread_self();
  std::thread interrupt_thread([main_thread, &freeze_returned] {
    while (!freeze_returned.load(std::memory_order_acquire)) {
      usleep(10'000);
      if (freeze_returned.load(std::memory_order_acquire)) {
        break;
      }
      EXPECT_EQ(0, pthread_kill(main_thread, SIGUSR1));
    }
  });

  freeze_info.timeout_ms = 5000;
  EXPECT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallFailsWithErrno(EINTR));
  freeze_returned.store(true, std::memory_order_release);
  interrupt_thread.join();

  allow_reply_1.poker.poke();
  client_thread_1.join();

  // Phase 3: Without calling BINDER_FREEZE(enable = 0), start another two-way transaction. Because
  // the interrupted BINDER_FREEZE rolled back the freeze state, this transaction is delivered
  // rather than rejected with BR_FROZEN_REPLY.
  std::thread client_thread_2([&] {
    BinderReadResult res =
        ReadUntil(binder, SendTwoWayTransaction(binder, kServiceManagerHandle), BR_REPLY);
    EXPECT_TRUE(res.Contains(BR_REPLY));
  });

  txn2_buffer_freed.holder.hold();

  // Unblock the context manager's BC_REPLY slightly after starting a blocking BINDER_FREEZE.
  std::thread delayed_reply([&] {
    usleep(50'000);
    allow_reply_2.poker.poke();
  });

  freeze_info.timeout_ms = 2000;
  ASSERT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallSucceeds());

  delayed_reply.join();
  client_thread_2.join();

  // Once frozen with no pending transactions, BINDER_GET_FROZEN_INFO reports sync_recv == 0 on
  // both the receiver and the sender (even before the sender frees its BR_REPLY buffer).
  status = {.pid = static_cast<uint32_t>(manager_pid)};
  ASSERT_THAT(ioctl(binder.get(), BINDER_GET_FROZEN_INFO, &status), SyscallSucceeds());
  EXPECT_EQ(status.sync_recv, 0u);
  EXPECT_EQ(status.async_recv, 0u);

  client_status = {.pid = static_cast<uint32_t>(getpid())};
  ASSERT_THAT(ioctl(binder.get(), BINDER_GET_FROZEN_INFO, &client_status), SyscallSucceeds());
  EXPECT_EQ(client_status.sync_recv, 0u);
  EXPECT_EQ(client_status.async_recv, 0u);

  // A synchronous transaction to the frozen process fails with BR_FROZEN_REPLY and sets bit 0 of
  // sync_recv.
  EXPECT_TRUE(
      ReadUntil(binder, SendTwoWayTransaction(binder, kServiceManagerHandle), BR_FROZEN_REPLY)
          .Contains(BR_FROZEN_REPLY));

  status = {.pid = static_cast<uint32_t>(manager_pid)};
  ASSERT_THAT(ioctl(binder.get(), BINDER_GET_FROZEN_INFO, &status), SyscallSucceeds());
  EXPECT_EQ(status.sync_recv, 1u);
  EXPECT_EQ(status.async_recv, 0u);

  // A oneway transaction to the frozen process returns BR_TRANSACTION_PENDING_FROZEN and sets
  // async_recv. Once the process is thawed, the buffered oneway transaction is treated as pending
  // until the receiver reads and frees its buffer.
  EXPECT_THAT(WriteRead(binder, &oneway_txn, sizeof(oneway_txn)).commands,
              testing::ElementsAre(BR_TRANSACTION_PENDING_FROZEN));

  status = {.pid = static_cast<uint32_t>(manager_pid)};
  ASSERT_THAT(ioctl(binder.get(), BINDER_GET_FROZEN_INFO, &status), SyscallSucceeds());
  EXPECT_EQ(status.async_recv, 1u);

  // Unfreeze the process.
  freeze_info.enable = 0;
  freeze_info.timeout_ms = 0;
  ASSERT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallSucceeds());

  status = {.pid = static_cast<uint32_t>(manager_pid)};
  ASSERT_THAT(ioctl(binder.get(), BINDER_GET_FROZEN_INFO, &status), SyscallSucceeds());
  EXPECT_EQ(status.sync_recv, 2u);
  EXPECT_EQ(status.async_recv, 0u);

  freeze_info.enable = 1;
  freeze_info.timeout_ms = 0;
  EXPECT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallFailsWithErrno(EAGAIN));

  done.poker.poke();
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BinderTest, FreezeWithMoreThan16BinderFds) {
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  auto ready = test_helper::MakeRendezvous();
  auto done = test_helper::MakeRendezvous();

  pid_t target_pid = fork_helper.RunInForkedProcess([&] {
    done.poker = {};
    constexpr size_t kBinderFdCount = 20;
    std::vector<fbl::unique_fd> binders;
    binders.reserve(kBinderFdCount);
    for (size_t i = 0; i < kBinderFdCount; ++i) {
      fbl::unique_fd fd = OpenBinder();
      ASSERT_TRUE(fd) << strerror(errno);
      binders.push_back(std::move(fd));
    }

    ready.poker.poke();
    done.holder.hold();
  });
  ready.poker = {};
  done.holder = {};
  ready.holder.hold();
  ASSERT_GT(target_pid, 0);
  ASSERT_FALSE(HasFailure());

  fbl::unique_fd binder = OpenBinder();
  ASSERT_TRUE(binder) << strerror(errno);

  binder_freeze_info freeze_info = {
      .pid = static_cast<uint32_t>(target_pid),
      .enable = 1,
      .timeout_ms = 0,
  };
  EXPECT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallSucceeds());

  freeze_info.enable = 0;
  EXPECT_THAT(ioctl(binder.get(), BINDER_FREEZE, &freeze_info), SyscallSucceeds());

  done.poker.poke();
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BinderTest, UnknownObjectFlagsRetained) {
  using namespace starnix_binder;
  constexpr uint32_t kUnknownFlag = 0x80000000u;
  constexpr uint32_t kExpectedFlags = kLocalObject.flags | kUnknownFlag;
  static_assert(kExpectedFlags != kLocalObject.flags);

  auto extract_object = [](const binder_transaction_data& tx, flat_binder_object* out) {
    ASSERT_EQ(tx.offsets_size, sizeof(binder_size_t));
    ASSERT_NE(tx.data.ptr.offsets, 0u);
    ASSERT_NE(tx.data.ptr.buffer, 0u);
    binder_size_t obj_offset = 0;
    memcpy(&obj_offset, reinterpret_cast<const void*>(static_cast<uintptr_t>(tx.data.ptr.offsets)),
           sizeof(obj_offset));
    ASSERT_GE(tx.data_size, sizeof(flat_binder_object));
    ASSERT_LE(obj_offset, tx.data_size - sizeof(flat_binder_object));
    memcpy(
        out,
        reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(tx.data.ptr.buffer)) + obj_offset,
        sizeof(*out));
  };

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  test_helper::ScopedPipe done_pipe;
  auto ready = test_helper::MakeRendezvous();

  fork_helper.RunInForkedProcess([&] {
    done_pipe.WriteSide().reset();
    auto fd_and_mapping = OpenBinderAndMap(TestPath("binderfs"));
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());
    const fbl::unique_fd& cm_binder = fd_and_mapping.fd_;

    flat_binder_object ctx_mgr_obj = {};
    ctx_mgr_obj.hdr.type = BINDER_TYPE_BINDER;
    ctx_mgr_obj.flags = FLAT_BINDER_FLAG_ACCEPTS_FDS | kUnknownFlag;
    ASSERT_THAT(ioctl(cm_binder.get(), BINDER_SET_CONTEXT_MGR_EXT, &ctx_mgr_obj),
                SyscallSucceeds());
    EnterLooper(cm_binder);
    ready.poker.poke();

    while (true) {
      struct pollfd pfds[2] = {
          {.fd = cm_binder.get(), .events = POLLIN, .revents = 0},
          {.fd = done_pipe.ReadSide().get(), .events = POLLIN, .revents = 0},
      };
      int ready_fds = HANDLE_EINTR(poll(pfds, 2, 10'000));
      ASSERT_THAT(ready_fds, SyscallSucceeds());
      ASSERT_GT(ready_fds, 0) << "timed out waiting for binder transaction or done signal";
      if (pfds[1].revents & (POLLIN | POLLHUP)) {
        break;
      }
      if (pfds[0].revents & POLLIN) {
        BinderReadResult cm_read = WriteRead(cm_binder, nullptr, 0);
        if (!cm_read.transactions.empty()) {
          flat_binder_object received_obj = {};
          ASSERT_NO_FATAL_FAILURE(extract_object(cm_read.transactions.front(), &received_obj));
          EXPECT_EQ(received_obj.hdr.type, BINDER_TYPE_HANDLE);
          EXPECT_EQ(received_obj.flags, kExpectedFlags);

          binder_size_t reply_offset = 0;
          const ReplyWriteBuffer reply = {
              .command = BC_REPLY,
              .data = TransactionDataWithObject(0, 0, &received_obj, &reply_offset),
          };
          EXPECT_THAT(WriteRead(cm_binder, &reply, sizeof(reply)).commands,
                      testing::ElementsAre(BR_TRANSACTION_COMPLETE));
        }
      }
    }
  });
  done_pipe.ReadSide().reset();
  ready.poker = test_helper::Poker();
  ready.holder.hold();

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  flat_binder_object obj = kLocalObject;
  obj.flags = kExpectedFlags;
  binder_size_t offset = 0;
  const TransactionWriteBuffer tx = {
      .command = BC_TRANSACTION,
      .data = TransactionDataWithObject(kServiceManagerHandle, 0, &obj, &offset),
  };
  BinderReadResult result = ReadUntil(binder, WriteRead(binder, &tx, sizeof(tx)), BR_REPLY);
  EXPECT_TRUE(result.Contains(BR_TRANSACTION_COMPLETE));
  EXPECT_TRUE(result.Contains(BR_REPLY));
  EXPECT_FALSE(result.Contains(BR_ERROR));
  EXPECT_FALSE(result.Contains(BR_FAILED_REPLY));
  ASSERT_EQ(result.transactions.size(), 1u);
  flat_binder_object replied_obj = {};
  ASSERT_NO_FATAL_FAILURE(extract_object(result.transactions.front(), &replied_obj));
  EXPECT_EQ(replied_obj.hdr.type, BINDER_TYPE_BINDER);
  EXPECT_EQ(replied_obj.flags, kExpectedFlags);

  ASSERT_THAT(write(done_pipe.WriteSide().get(), "", 1), SyscallSucceedsWithValue(1));
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BinderTest, ScatterGatherOverlappingAndUnalignedOffsetsRejected) {
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  auto done = test_helper::MakeRendezvous();

  ForkContextManager(fork_helper, TestPath("binderfs"), [&](const fbl::unique_fd& binder) {
    done.poker = {};
    done.holder.hold();
  });
  done.holder = {};

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  auto expect_tx_rejected = [&](const SgTransactionWriteBuffer& tx) {
    BinderReadResult result = WriteRead(binder, &tx, sizeof(tx));
    while (!result.Contains(BR_FAILED_REPLY) && !result.Contains(BR_ERROR) &&
           !result.Contains(BR_DEAD_REPLY) && !testing::Test::HasFailure()) {
      BinderReadResult next = WriteRead(binder, nullptr, 0);
      result.commands.insert(result.commands.end(), next.commands.begin(), next.commands.end());
    }
    EXPECT_TRUE(result.Contains(BR_FAILED_REPLY));
    EXPECT_FALSE(result.Contains(BR_ERROR));
  };

  uint8_t child_buf[64] = {};

  // 1. Non-monotonic / overlapping object offsets: offsets[1] < offsets[0] + sizeof(object).
  {
    binder_buffer_object objects[2] = {};
    objects[0].hdr.type = BINDER_TYPE_PTR;
    objects[0].buffer = reinterpret_cast<binder_uintptr_t>(child_buf);
    objects[0].length = 16;
    objects[1].hdr.type = BINDER_TYPE_PTR;
    objects[1].buffer = reinterpret_cast<binder_uintptr_t>(child_buf);
    objects[1].length = 16;

    binder_size_t offsets[2] = {sizeof(binder_buffer_object), 0};

    SgTransactionWriteBuffer tx = {};
    tx.sg_data.transaction_data.target.handle = kServiceManagerHandle;
    tx.sg_data.transaction_data.data_size = sizeof(objects);
    tx.sg_data.transaction_data.offsets_size = sizeof(offsets);
    tx.sg_data.transaction_data.data.ptr.buffer = reinterpret_cast<binder_uintptr_t>(objects);
    tx.sg_data.transaction_data.data.ptr.offsets = reinterpret_cast<binder_uintptr_t>(offsets);
    tx.sg_data.buffers_size = 64;

    expect_tx_rejected(tx);
  }

  // 2. Unaligned object offset in offsets buffer.
  {
    alignas(8) uint8_t raw_data[sizeof(binder_buffer_object) + 8] = {};
    binder_buffer_object obj = {};
    obj.hdr.type = BINDER_TYPE_PTR;
    obj.buffer = reinterpret_cast<binder_uintptr_t>(child_buf);
    obj.length = 16;
    memcpy(raw_data + 1, &obj, sizeof(obj));

    binder_size_t offset = 1;

    SgTransactionWriteBuffer tx = {};
    tx.sg_data.transaction_data.target.handle = kServiceManagerHandle;
    tx.sg_data.transaction_data.data_size = sizeof(raw_data);
    tx.sg_data.transaction_data.offsets_size = sizeof(offset);
    tx.sg_data.transaction_data.data.ptr.buffer = reinterpret_cast<binder_uintptr_t>(raw_data);
    tx.sg_data.transaction_data.data.ptr.offsets = reinterpret_cast<binder_uintptr_t>(&offset);
    tx.sg_data.buffers_size = 64;

    expect_tx_rejected(tx);
  }

  // 3. Scatter-gather buffer length exceeding declared buffers_size.
  {
    binder_buffer_object obj = {};
    obj.hdr.type = BINDER_TYPE_PTR;
    obj.buffer = reinterpret_cast<binder_uintptr_t>(child_buf);
    obj.length = sizeof(child_buf);
    binder_size_t offset = 0;

    SgTransactionWriteBuffer tx = {};
    tx.sg_data.transaction_data.target.handle = kServiceManagerHandle;
    tx.sg_data.transaction_data.data_size = sizeof(obj);
    tx.sg_data.transaction_data.offsets_size = sizeof(offset);
    tx.sg_data.transaction_data.data.ptr.buffer = reinterpret_cast<binder_uintptr_t>(&obj);
    tx.sg_data.transaction_data.data.ptr.offsets = reinterpret_cast<binder_uintptr_t>(&offset);
    tx.sg_data.buffers_size = 8;

    expect_tx_rejected(tx);
  }

  done.poker.poke();
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

// Flag of a BC_REPLY requesting that its BR_TRANSACTION_COMPLETE is returned along with the next
// command for the replying thread, rather than on its own. It is not in the UAPI headers yet.
constexpr uint32_t kTfDeferComplete = 0x80;

// The BR_TRANSACTION_COMPLETE of a reply sent with TF_DEFER_COMPLETE is returned along with the
// next transaction, so that a looper replies and receives the next transaction with a single
// write/read.
TEST_F(BinderTest, DeferredTransactionCompleteIsReadWithNextTransaction) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "TF_DEFER_COMPLETE is not supported by Linux yet.";
  }
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  ForkContextManager(fork_helper, TestPath("binderfs"), [](const fbl::unique_fd& binder) {
    ASSERT_TRUE(ReadUntil(binder, BR_TRANSACTION).Contains(BR_TRANSACTION));
    const ReplyWriteBuffer reply = {.command = BC_REPLY, .data = {.flags = kTfDeferComplete}};
    EXPECT_THAT(WriteRead(binder, &reply, sizeof(reply)).commands,
                testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_TRANSACTION));
    EXPECT_THAT(SendEmptyReply(binder).commands, testing::ElementsAre(BR_TRANSACTION_COMPLETE));
  });

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  for (int i = 0; i < 2; ++i) {
    EXPECT_THAT(SendTwoWayTransaction(binder_and_map.fd_, kServiceManagerHandle).commands,
                testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_REPLY));
  }
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

// A BR_TRANSACTION_COMPLETE deferred with TF_DEFER_COMPLETE does not make the binder readable on
// its own: it is only read along with the next command for the replying thread.
TEST_F(BinderTest, DeferredTransactionCompleteDoesNotMakeBinderReadable) {
  if (!test_helper::IsStarnix()) {
    GTEST_SKIP() << "TF_DEFER_COMPLETE is not supported by Linux yet.";
  }
  using namespace starnix_binder;
  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  // Signaled by the context manager once it has checked that its binder is not readable.
  auto not_readable = test_helper::MakeRendezvous();
  ForkContextManager(fork_helper, TestPath("binderfs"), [&](const fbl::unique_fd& binder) {
    not_readable.holder = {};
    ASSERT_TRUE(ReadUntil(binder, BR_TRANSACTION).Contains(BR_TRANSACTION));
    // Reply without reading.
    const ReplyWriteBuffer reply = {.command = BC_REPLY, .data = {.flags = kTfDeferComplete}};
    Write(binder, &reply, sizeof(reply));
    struct pollfd pfd = {.fd = binder.get(), .events = POLLIN, .revents = 0};
    EXPECT_THAT(poll(&pfd, 1, 0), SyscallSucceedsWithValue(0));
    not_readable.poker.poke();

    // The next transaction makes the binder readable, and is read along with the
    // BR_TRANSACTION_COMPLETE.
    EXPECT_THAT(HANDLE_EINTR(poll(&pfd, 1, 10'000)), SyscallSucceedsWithValue(1));
    EXPECT_THAT(WriteRead(binder, nullptr, 0).commands,
                testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_TRANSACTION));
    EXPECT_THAT(SendEmptyReply(binder).commands, testing::ElementsAre(BR_TRANSACTION_COMPLETE));
  });
  not_readable.poker = {};

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;
  EXPECT_THAT(SendTwoWayTransaction(binder, kServiceManagerHandle).commands,
              testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_REPLY));
  // Only send the next transaction once the context manager has checked that its binder is not
  // readable.
  not_readable.holder.hold();
  EXPECT_THAT(SendTwoWayTransaction(binder, kServiceManagerHandle).commands,
              testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_REPLY));
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BinderTest, TransactionErrorsWithoutContextManager) {
  using namespace starnix_binder;
  const bool has_extended_error = HasExtendedErrorFeature(TestPath("binderfs"));

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  // 1. Missing context manager produces BR_DEAD_REPLY and ee.param == -EINVAL.
  {
    BinderReadResult result = SendTwoWayTransaction(binder, kServiceManagerHandle);
    EXPECT_THAT(result.commands, testing::ElementsAre(BR_DEAD_REPLY));
    ExpectExtendedError(binder, has_extended_error, BR_DEAD_REPLY, -EINVAL);
  }

  // 2. Invalid handle produces BR_FAILED_REPLY and ee.param == -EINVAL.
  {
    BinderReadResult result = SendTwoWayTransaction(binder, /*handle=*/99);
    EXPECT_THAT(result.commands, testing::ElementsAre(BR_FAILED_REPLY));
    ExpectExtendedError(binder, has_extended_error, BR_FAILED_REPLY, -EINVAL);
  }

  // 3. BC_REPLY with empty call stack produces BR_FAILED_REPLY and ee.param == -EPROTO.
  {
    BinderReadResult result = SendEmptyReply(binder);
    EXPECT_THAT(result.commands, testing::ElementsAre(BR_FAILED_REPLY));
    ExpectExtendedError(binder, has_extended_error, BR_FAILED_REPLY, -EPROTO);
  }
}

TEST_F(BinderTest, TransactionAndReplyErrorsWithContextManager) {
  using namespace starnix_binder;
  constexpr uint32_t kMalformedReplyCode = 1;
  const bool has_extended_error = HasExtendedErrorFeature(TestPath("binderfs"));

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  test_helper::ScopedPipe done_pipe;
  ForkContextManager(fork_helper, TestPath("binderfs"), [&](const fbl::unique_fd& cm_binder) {
    while (true) {
      struct pollfd pfds[2] = {
          {.fd = cm_binder.get(), .events = POLLIN, .revents = 0},
          {.fd = done_pipe.ReadSide().get(), .events = POLLIN, .revents = 0},
      };
      int ready = HANDLE_EINTR(poll(pfds, 2, 10'000));
      ASSERT_THAT(ready, SyscallSucceeds());
      ASSERT_GT(ready, 0) << "timed out waiting for binder transaction or done signal";
      if (pfds[1].revents & (POLLIN | POLLHUP)) {
        break;
      }
      if (pfds[0].revents & POLLIN) {
        BinderReadResult cm_read = WriteRead(cm_binder, nullptr, 0);
        for (const binder_transaction_data& tx : cm_read.transactions) {
          if (tx.code == kMalformedReplyCode) {
            const ReplyWriteBuffer bad_reply = {
                .command = BC_REPLY,
                .data = {
                    .data_size = 16,
                    .data = {.ptr = {.buffer = 0, .offsets = 0}},
                },
            };
            EXPECT_THAT(WriteRead(cm_binder, &bad_reply, sizeof(bad_reply)).commands,
                        testing::ElementsAre(BR_TRANSACTION_COMPLETE));
          } else {
            EXPECT_THAT(SendEmptyReply(cm_binder).commands,
                        testing::ElementsAre(BR_TRANSACTION_COMPLETE));
          }
        }
      }
    }
  });
  auto cleanup_cm = fit::defer([&] {
    if (done_pipe.WriteSide().is_valid()) {
      EXPECT_THAT(write(done_pipe.WriteSide().get(), "", 1), SyscallSucceedsWithValue(1));
    }
    EXPECT_TRUE(fork_helper.WaitForChildren());
  });

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  // 1. EFAULT copying transaction payload produces BR_FAILED_REPLY and ee.param == -EFAULT.
  {
    const TransactionWriteBuffer tx = {
        .command = BC_TRANSACTION,
        .data = {
            .target = {.handle = kServiceManagerHandle},
            .data_size = 16,
            .data = {.ptr = {.buffer = 0, .offsets = 0}},
        },
    };
    BinderReadResult result = WriteRead(binder, &tx, sizeof(tx));
    EXPECT_THAT(result.commands, testing::ElementsAre(BR_FAILED_REPLY));
    ExpectExtendedError(binder, has_extended_error, BR_FAILED_REPLY, -EFAULT);
  }

  // 2. Malformed scatter-gather transaction produces BR_FAILED_REPLY and ee.param == -EINVAL.
  {
    uint8_t child_buf[16] = {};
    binder_buffer_object obj = {};
    obj.hdr.type = BINDER_TYPE_PTR;
    obj.buffer = reinterpret_cast<binder_uintptr_t>(child_buf);
    obj.length = sizeof(child_buf);
    binder_size_t offset = 1;  // unaligned

    SgTransactionWriteBuffer tx = {};
    tx.sg_data.transaction_data.target.handle = kServiceManagerHandle;
    tx.sg_data.transaction_data.data_size = sizeof(obj);
    tx.sg_data.transaction_data.offsets_size = sizeof(offset);
    tx.sg_data.transaction_data.data.ptr.buffer = reinterpret_cast<binder_uintptr_t>(&obj);
    tx.sg_data.transaction_data.data.ptr.offsets = reinterpret_cast<binder_uintptr_t>(&offset);
    tx.sg_data.buffers_size = 64;

    BinderReadResult result = WriteRead(binder, &tx, sizeof(tx));
    EXPECT_THAT(result.commands, testing::ElementsAre(BR_FAILED_REPLY));
    ExpectExtendedError(binder, has_extended_error, BR_FAILED_REPLY, -EINVAL);
  }

  // 3. Malformed BC_REPLY from the server produces BR_FAILED_REPLY and ee.param == -EFAULT on the
  // waiting caller while the server receives BR_TRANSACTION_COMPLETE.
  {
    const TransactionWriteBuffer tx = {
        .command = BC_TRANSACTION,
        .data = {.target = {.handle = kServiceManagerHandle}, .code = kMalformedReplyCode},
    };
    BinderReadResult result = ReadUntil(binder, WriteRead(binder, &tx, sizeof(tx)), BR_REPLY);
    EXPECT_THAT(result.commands, testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_FAILED_REPLY));
    ExpectExtendedError(binder, has_extended_error, BR_FAILED_REPLY, -EFAULT);
  }
}

TEST_F(BinderTest, GetNodeInfoForRef) {
  using namespace starnix_binder;

  struct __attribute__((packed)) RefCmd {
    binder_driver_command_protocol command;
    uint32_t handle;
  };
  struct __attribute__((packed)) RefDoneCmd {
    binder_driver_command_protocol command;
    struct binder_ptr_cookie ptr_cookie;
  };

  auto extract_handle = [](const binder_transaction_data& tx, uint32_t* out_handle) {
    ASSERT_EQ(tx.offsets_size, sizeof(binder_size_t));
    ASSERT_NE(tx.data.ptr.offsets, 0u);
    ASSERT_NE(tx.data.ptr.buffer, 0u);
    binder_size_t obj_offset = 0;
    memcpy(&obj_offset, reinterpret_cast<const void*>(static_cast<uintptr_t>(tx.data.ptr.offsets)),
           sizeof(obj_offset));
    ASSERT_GE(tx.data_size, sizeof(flat_binder_object));
    ASSERT_LE(obj_offset, tx.data_size - sizeof(flat_binder_object));
    flat_binder_object obj = {};
    memcpy(
        &obj,
        reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(tx.data.ptr.buffer)) + obj_offset,
        sizeof(obj));
    ASSERT_EQ(obj.hdr.type, BINDER_TYPE_HANDLE);
    *out_handle = obj.handle;
  };

  // Before any context manager is registered: NULL -> EFAULT, non-zero reserved -> EINVAL
  // (validated before EPERM), valid input -> EPERM.
  {
    fbl::unique_fd pre_cm_binder = OpenBinder();
    ASSERT_TRUE(pre_cm_binder) << strerror(errno);

    EXPECT_THAT(ioctl(pre_cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, nullptr),
                SyscallFailsWithErrno(EFAULT));

    binder_node_info_for_ref bad_reserved = {.handle = 1, .reserved1 = 1};
    EXPECT_THAT(ioctl(pre_cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &bad_reserved),
                SyscallFailsWithErrno(EINVAL));

    binder_node_info_for_ref info = {.handle = 1};
    EXPECT_THAT(ioctl(pre_cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &info),
                SyscallFailsWithErrno(EPERM));
  }

  test_helper::ForkHelper fork_helper;
  fork_helper.OnlyWaitForForkedChildren();
  fork_helper.KillChildrenOnDestroy();

  auto provider_acked = test_helper::MakeRendezvous();
  auto cm_ready_for_client = test_helper::MakeRendezvous();
  auto client_holds_handle = test_helper::MakeRendezvous();
  auto cm_checked_two = test_helper::MakeRendezvous();
  auto client_released_handle = test_helper::MakeRendezvous();

  ForkContextManager(fork_helper, TestPath("binderfs"), [&](const fbl::unique_fd& cm_binder) {
    provider_acked.poker = {};
    cm_ready_for_client.holder = {};
    client_holds_handle.poker = {};
    cm_checked_two.holder = {};
    client_released_handle.poker = {};

    // Receive the provider's binder object, acquire a persistent strong reference, free the
    // transaction buffer, and reply.
    BinderReadResult reg = ReadUntil(cm_binder, BR_TRANSACTION);
    ASSERT_EQ(reg.transactions.size(), 1u);
    const binder_transaction_data& reg_tx = reg.transactions[0];
    uint32_t handle = 0;
    ASSERT_NO_FATAL_FAILURE(extract_handle(reg_tx, &handle));

    AcquireBinderHandle(cm_binder, handle);
    FreeBinderBuffer(cm_binder, reg_tx.data.ptr.buffer);
    EXPECT_THAT(SendEmptyReply(cm_binder).commands, testing::ElementsAre(BR_TRANSACTION_COMPLETE));

    // Wait for the provider to acknowledge BR_ACQUIRE (and BR_INCREFS on Linux) so node
    // local refcounts have settled before querying.
    ASSERT_TRUE(provider_acked.holder.hold(std::chrono::seconds(10)));

    // 0 external clients: only the context manager holds a strong reference.
    binder_node_info_for_ref info = {.handle = handle};
    ASSERT_THAT(ioctl(cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &info), SyscallSucceeds());
    EXPECT_EQ(info.handle, handle);
    EXPECT_EQ(info.strong_count, 1u);
    EXPECT_EQ(info.weak_count, 0u);
    EXPECT_EQ(info.reserved1, 0u);
    EXPECT_EQ(info.reserved2, 0u);
    EXPECT_EQ(info.reserved3, 0u);

    // NULL pointer returns EFAULT.
    EXPECT_THAT(ioctl(cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, nullptr),
                SyscallFailsWithErrno(EFAULT));

    // Non-zero output or reserved fields return EINVAL.
    const std::array<binder_node_info_for_ref, 5> bad_inputs = {{
        {.handle = handle, .strong_count = 1},
        {.handle = handle, .weak_count = 1},
        {.handle = handle, .reserved1 = 1},
        {.handle = handle, .reserved2 = 1},
        {.handle = handle, .reserved3 = 1},
    }};
    for (binder_node_info_for_ref bad : bad_inputs) {
      EXPECT_THAT(ioctl(cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &bad),
                  SyscallFailsWithErrno(EINVAL));
    }

    // Handle 0 (context manager) and an unknown handle return EINVAL.
    for (uint32_t bad_handle : {0u, handle + 99u}) {
      binder_node_info_for_ref bad = {.handle = bad_handle};
      EXPECT_THAT(ioctl(cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &bad),
                  SyscallFailsWithErrno(EINVAL));
    }

    // Hand the object to a second client process and observe strong_count rise to 2, then drop
    // back to 1 once the client releases its handle.
    cm_ready_for_client.poker.poke();

    BinderReadResult get_req = ReadUntil(cm_binder, BR_TRANSACTION);
    ASSERT_EQ(get_req.transactions.size(), 1u);
    FreeBinderBuffer(cm_binder, get_req.transactions[0].data.ptr.buffer);

    const flat_binder_object reply_obj = {
        .hdr = {.type = BINDER_TYPE_HANDLE},
        .flags = 0x7f | FLAT_BINDER_FLAG_ACCEPTS_FDS,
        .handle = handle,
        .cookie = 0,
    };
    const binder_size_t reply_offset = 0;
    const ReplyWriteBuffer reply = {
        .command = BC_REPLY,
        .data = TransactionDataWithObject(0, 0, &reply_obj, &reply_offset),
    };
    EXPECT_THAT(WriteRead(cm_binder, &reply, sizeof(reply)).commands,
                testing::ElementsAre(BR_TRANSACTION_COMPLETE));

    ASSERT_TRUE(client_holds_handle.holder.hold(std::chrono::seconds(10)));
    info = {.handle = handle};
    ASSERT_THAT(ioctl(cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &info), SyscallSucceeds());
    EXPECT_EQ(info.strong_count, 2u);
    EXPECT_EQ(info.weak_count, 0u);

    // While the second client still holds its strong handle, remote BC_INCREFS does not increment
    // weak_count, and releasing the context manager's strong ref leaves a weak-only handle that
    // must be rejected with EINVAL even though the node's strong count is still 1.
    const RefCmd increfs_cmd = {.command = BC_INCREFS, .handle = handle};
    Write(cm_binder, &increfs_cmd, sizeof(increfs_cmd));
    info = {.handle = handle};
    ASSERT_THAT(ioctl(cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &info), SyscallSucceeds());
    EXPECT_EQ(info.strong_count, 2u);
    EXPECT_EQ(info.weak_count, 0u);

    const RefCmd release_cmd = {.command = BC_RELEASE, .handle = handle};
    Write(cm_binder, &release_cmd, sizeof(release_cmd));
    info = {.handle = handle};
    EXPECT_THAT(ioctl(cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &info),
                SyscallFailsWithErrno(EINVAL));

    // Re-acquire the strong reference and drop the weak reference before letting the client
    // release its handle.
    AcquireBinderHandle(cm_binder, handle);
    const RefCmd decrefs_cmd = {.command = BC_DECREFS, .handle = handle};
    Write(cm_binder, &decrefs_cmd, sizeof(decrefs_cmd));
    info = {.handle = handle};
    ASSERT_THAT(ioctl(cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &info), SyscallSucceeds());
    EXPECT_EQ(info.strong_count, 2u);
    EXPECT_EQ(info.weak_count, 0u);

    cm_checked_two.poker.poke();
    ASSERT_TRUE(client_released_handle.holder.hold(std::chrono::seconds(10)));
    info = {.handle = handle};
    ASSERT_THAT(ioctl(cm_binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &info), SyscallSucceeds());
    EXPECT_EQ(info.strong_count, 1u);
    EXPECT_EQ(info.weak_count, 0u);

    Write(cm_binder, &release_cmd, sizeof(release_cmd));
  });
  provider_acked.holder = {};
  cm_ready_for_client.poker = {};
  client_holds_handle.holder = {};
  cm_checked_two.poker = {};
  client_released_handle.holder = {};

  auto binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
  ASSERT_TRUE(binder_and_map.fd_);
  ASSERT_THAT(binder_and_map.mapping_, SyscallResultIsOk());
  const auto& binder = binder_and_map.fd_;

  // Non-context-manager gets EPERM (even for an unknown handle), while non-zero reserved1
  // still fails earlier with EINVAL.
  {
    binder_node_info_for_ref bad_reserved = {.handle = 99, .reserved1 = 1};
    EXPECT_THAT(ioctl(binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &bad_reserved),
                SyscallFailsWithErrno(EINVAL));

    binder_node_info_for_ref non_mgr = {.handle = 99};
    EXPECT_THAT(ioctl(binder.get(), BINDER_GET_NODE_INFO_FOR_REF, &non_mgr),
                SyscallFailsWithErrno(EPERM));
  }

  // Register kLocalObject with the context manager and acknowledge refcount commands.
  const flat_binder_object obj = kLocalObject;
  const binder_size_t offset = 0;
  const TransactionWriteBuffer reg_tx = {
      .command = BC_TRANSACTION,
      .data = TransactionDataWithObject(kServiceManagerHandle, 0, &obj, &offset),
  };
  BinderReadResult result = ReadUntil(binder, WriteRead(binder, &reg_tx, sizeof(reg_tx)), BR_REPLY);
  ASSERT_TRUE(result.Contains(BR_REPLY));
  if (!result.Contains(BR_ACQUIRE)) {
    result = ReadUntil(binder, std::move(result), BR_ACQUIRE);
  }
  ASSERT_TRUE(result.Contains(BR_ACQUIRE));
  if (!result.transactions.empty()) {
    FreeBinderBuffer(binder, result.transactions[0].data.ptr.buffer);
  }
  if (result.Contains(BR_INCREFS)) {
    const RefDoneCmd increfs_done = {
        .command = BC_INCREFS_DONE,
        .ptr_cookie = {.ptr = kLocalObject.binder, .cookie = kLocalObject.cookie},
    };
    Write(binder, &increfs_done, sizeof(increfs_done));
  }
  const RefDoneCmd acquire_done = {
      .command = BC_ACQUIRE_DONE,
      .ptr_cookie = {.ptr = kLocalObject.binder, .cookie = kLocalObject.cookie},
  };
  Write(binder, &acquire_done, sizeof(acquire_done));
  provider_acked.poker.poke();

  ASSERT_TRUE(cm_ready_for_client.holder.hold(std::chrono::seconds(10)));

  fork_helper.RunInForkedProcess([&] {
    provider_acked.poker = {};
    cm_ready_for_client.holder = {};

    auto c_binder_and_map = OpenBinderAndMap(TestPath("binderfs"));
    ASSERT_TRUE(c_binder_and_map.fd_);
    ASSERT_THAT(c_binder_and_map.mapping_, SyscallResultIsOk());
    const auto& c_binder = c_binder_and_map.fd_;

    BinderReadResult reply =
        ReadUntil(c_binder, SendTwoWayTransaction(c_binder, kServiceManagerHandle), BR_REPLY);
    ASSERT_TRUE(reply.Contains(BR_REPLY));
    ASSERT_EQ(reply.transactions.size(), 1u);
    const binder_transaction_data& reply_tx = reply.transactions[0];
    uint32_t c_handle = 0;
    ASSERT_NO_FATAL_FAILURE(extract_handle(reply_tx, &c_handle));

    AcquireBinderHandle(c_binder, c_handle);
    FreeBinderBuffer(c_binder, reply_tx.data.ptr.buffer);

    client_holds_handle.poker.poke();
    ASSERT_TRUE(cm_checked_two.holder.hold(std::chrono::seconds(10)));

    const RefCmd release_cmd = {.command = BC_RELEASE, .handle = c_handle};
    Write(c_binder, &release_cmd, sizeof(release_cmd));
    client_released_handle.poker.poke();
  });
  client_holds_handle.poker = {};
  cm_checked_two.holder = {};
  client_released_handle.poker = {};

  EXPECT_TRUE(fork_helper.WaitForChildren());
}

}  // namespace

namespace starnix_binder {

class WithoutSEStarnix : public WithOrWithoutSEStarnix {
 public:
  pid_t SpawnManager(test_helper::ForkHelper& fork_helper, fit::closure manager_behavior) override {
    return fork_helper.RunInForkedProcess(std::move(manager_behavior));
  }
  pid_t SpawnProvider(test_helper::ForkHelper& fork_helper,
                      fit::closure provider_behavior) override {
    return fork_helper.RunInForkedProcess(std::move(provider_behavior));
  }
  pid_t SpawnClient(test_helper::ForkHelper& fork_helper, fit::closure client_behavior) override {
    return fork_helper.RunInForkedProcess(std::move(client_behavior));
  }
  void ValidateClientSecctxSeenByProvider(std::string_view secctx) override {
    // When SELinux is not active, the fallback security context is a single NUL byte,
    // which appears as an empty string.
    EXPECT_TRUE(secctx.empty());
  }
  bool SkipEntirely() override { return !test_helper::IsStarnix(); }
};

INSTANTIATE_TYPED_TEST_SUITE_P(BinderWithoutSEStarnix, ManagerProviderClientTest, WithoutSEStarnix);

}  // namespace starnix_binder
