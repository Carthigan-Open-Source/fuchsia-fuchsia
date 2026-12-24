// Copyright 2025 The Fuchsia Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/stdcompat/string_view.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

#include <array>
#include <cerrno>
#include <cstddef>
#include <cstring>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/binder/common.h"
#include "src/starnix/tests/syscalls/cpp/binder/manager_provider_client_test.h"
#include "src/starnix/tests/syscalls/cpp/binder_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "binder_policy"; }

namespace starnix_binder {

namespace {

/* The smallest possible value for which this test passes; otherwise arbitrary. */
constexpr size_t kReadBufferSize = 80;
constexpr uint32_t kRegisterHandleCode = 9001;

constexpr std::string_view kReplyClientLabel = "test_u:test_r:test_binder_reply_client_t:s0";
constexpr std::string_view kReplyServerOpenLabel =
    "test_u:test_r:test_binder_reply_server_open_t:s0";
constexpr std::string_view kReplyDenyImpersonateLabel =
    "test_u:test_r:test_binder_reply_deny_impersonate_t:s0";
constexpr std::string_view kReplyServerNoTransferLabel =
    "test_u:test_r:test_binder_reply_server_no_transfer_t:s0";
constexpr std::string_view kReplyThirdPartyLabel =
    "test_u:test_r:test_binder_reply_third_party_t:s0";
constexpr std::string_view kImpersonationAllowCallPreLabel =
    "test_u:test_r:test_binder_impersonation_allow_call_pretransition_t:s0";
constexpr std::string_view kImpersonationAllowImpersonatePostLabel =
    "test_u:test_r:test_binder_impersonation_allow_impersonate_posttransition_t:s0";
constexpr std::string_view kImpersonationDenyImpersonatePostLabel =
    "test_u:test_r:test_binder_impersonation_deny_impersonate_posttransition_t:s0";
constexpr std::string_view kTxImpersonateOpenLabel =
    "test_u:test_r:test_binder_tx_impersonate_open_t:s0";
constexpr std::string_view kTxImpersonatePostLabel =
    "test_u:test_r:test_binder_tx_impersonate_post_t:s0";

struct TwoObjectsAndFdPayload {
  flat_binder_object obj1;
  flat_binder_object obj2;
  binder_fd_object fd_obj;
};
static_assert(sizeof(TwoObjectsAndFdPayload) ==
              (2 * sizeof(flat_binder_object)) + sizeof(binder_fd_object));

constexpr std::array<binder_size_t, 2> kTwoObjectOffsets = {0, sizeof(flat_binder_object)};

constexpr std::array<binder_size_t, 3> kTwoObjectsAndFdOffsets = {
    offsetof(TwoObjectsAndFdPayload, obj1),
    offsetof(TwoObjectsAndFdPayload, obj2),
    offsetof(TwoObjectsAndFdPayload, fd_obj),
};

constexpr flat_binder_object MakeLocalBinderObject(binder_uintptr_t binder,
                                                   binder_uintptr_t cookie) {
  return {
      .hdr = {.type = BINDER_TYPE_BINDER},
      .flags = kLocalObject.flags,
      .binder = binder,
      .cookie = cookie,
  };
}

fbl::unique_fd CreateTempFileWithContent(const std::string& path, std::string_view content) {
  fbl::unique_fd fd(open(path.c_str(), O_CREAT | O_RDWR, 0600));
  EXPECT_TRUE(fd) << strerror(errno);
  if (fd) {
    EXPECT_THAT(write(fd.get(), content.data(), content.size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(content.size())));
    EXPECT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceeds());
  }
  return fd;
}

std::string ReadAllFromFd(int fd) {
  const off_t seek_res = lseek(fd, 0, SEEK_SET);
  EXPECT_THAT(seek_res, SyscallSucceeds());
  if (seek_res < 0) {
    return {};
  }
  std::string result;
  std::array<char, 128> buf = {};
  while (true) {
    ssize_t n = read(fd, buf.data(), buf.size());
    if (n < 0 && errno == EINTR) {
      continue;
    }
    EXPECT_THAT(n, SyscallSucceeds());
    if (n <= 0) {
      break;
    }
    result.append(buf.data(), static_cast<size_t>(n));
  }
  return result;
}

const void* BinderPtrToVoid(binder_uintptr_t ptr) {
  // Binder UAPI returns userspace mmap pointers encoded as `__u64` (`binder_uintptr_t`).
  return reinterpret_cast<const void*>(ptr);  // NOLINT(performance-no-int-to-ptr)
}

const char* BinderPtrToChar(binder_uintptr_t ptr) {
  return static_cast<const char*>(BinderPtrToVoid(ptr));
}

// Verifies that `txn` carries two translated non-zero `BINDER_TYPE_HANDLE` objects.
void ExpectTwoReceivedHandles(const binder_transaction_data& txn) {
  ASSERT_EQ(txn.data_size, 2 * sizeof(flat_binder_object));
  ASSERT_NE(txn.data.ptr.buffer, 0u);
  std::array<flat_binder_object, 2> received = {};
  memcpy(received.data(), BinderPtrToVoid(txn.data.ptr.buffer), sizeof(received));
  for (const auto& obj : received) {
    EXPECT_EQ(obj.hdr.type, static_cast<uint32_t>(BINDER_TYPE_HANDLE));
    if (obj.hdr.type == static_cast<uint32_t>(BINDER_TYPE_HANDLE)) {
      EXPECT_NE(obj.handle, 0u);
    }
  }
}

// Verifies that `txn` carries two translated non-zero `BINDER_TYPE_HANDLE` objects and a
// `BINDER_TYPE_FD` whose contents match `expected_fd_content`.
void ExpectTwoReceivedHandlesAndFd(const binder_transaction_data& txn,
                                   std::string_view expected_fd_content) {
  TwoObjectsAndFdPayload received = {};
  ASSERT_EQ(txn.data_size, sizeof(received));
  ASSERT_NE(txn.data.ptr.buffer, 0u);
  memcpy(&received, BinderPtrToVoid(txn.data.ptr.buffer), sizeof(received));
  for (const auto& obj : {received.obj1, received.obj2}) {
    EXPECT_EQ(obj.hdr.type, static_cast<uint32_t>(BINDER_TYPE_HANDLE));
    if (obj.hdr.type == static_cast<uint32_t>(BINDER_TYPE_HANDLE)) {
      EXPECT_NE(obj.handle, 0u);
    }
  }
  ASSERT_EQ(received.fd_obj.hdr.type, static_cast<uint32_t>(BINDER_TYPE_FD));
  fbl::unique_fd duped_fd(static_cast<int>(received.fd_obj.fd));
  EXPECT_EQ(ReadAllFromFd(duped_fd.get()), expected_fd_content);
}

// Sends a `BC_TRANSACTION` with optional payload/object offsets and reads until `until`.
BinderReadResult SendTransaction(int binder_fd, uint32_t target_handle, uint32_t code,
                                 uint32_t flags, const void* data, size_t data_size,
                                 const binder_size_t* offsets, size_t offsets_size,
                                 binder_driver_return_protocol until) {
  TransactionWriteBuffer tx = {
      .command = BC_TRANSACTION,
      .data = {
          .target = {.handle = target_handle},
          .code = code,
          .flags = flags,
          .data_size = data_size,
          .offsets_size = offsets_size,
          .data = {.ptr = {
                       .buffer = reinterpret_cast<binder_uintptr_t>(data),
                       .offsets = reinterpret_cast<binder_uintptr_t>(offsets),
                   }},
      },
  };
  return ReadUntil(binder_fd, WriteRead(binder_fd, &tx, sizeof(tx)), until);
}

BinderReadResult SendEmptyTransaction(int binder_fd, uint32_t target_handle, uint32_t code,
                                      uint32_t flags, binder_driver_return_protocol until) {
  return SendTransaction(binder_fd, target_handle, code, flags, nullptr, 0, nullptr, 0, until);
}

// Sends a `BC_REPLY` with optional payload/object offsets and reads until
// `BR_TRANSACTION_COMPLETE`.
BinderReadResult SendReply(int binder_fd, uint32_t code, const void* data = nullptr,
                           size_t data_size = 0, const binder_size_t* offsets = nullptr,
                           size_t offsets_size = 0) {
  ReplyWriteBuffer reply = {
      .command = BC_REPLY,
      .data = {
          .code = code,
          .data_size = data_size,
          .offsets_size = offsets_size,
          .data = {.ptr = {
                       .buffer = reinterpret_cast<binder_uintptr_t>(data),
                       .offsets = reinterpret_cast<binder_uintptr_t>(offsets),
                   }},
      },
  };
  return ReadUntil(binder_fd, WriteRead(binder_fd, &reply, sizeof(reply)), BR_TRANSACTION_COMPLETE);
}

// Sends a `BC_TRANSACTION_SG` or `BC_REPLY_SG` command carrying a single `BINDER_TYPE_PTR`
// scatter-gather payload and reads until `until`.
template <typename WriteBuffer>
BinderReadResult SendSgCommand(int binder_fd, binder_driver_command_protocol command,
                               uint32_t target_handle, uint32_t code, uint32_t flags,
                               std::string_view payload, binder_driver_return_protocol until) {
  struct binder_buffer_object sg_buf_obj = {
      .hdr = {.type = BINDER_TYPE_PTR},
      .flags = 0,
      .buffer = reinterpret_cast<binder_uintptr_t>(payload.data()),
      .length = payload.size(),
      .parent = 0,
      .parent_offset = 0,
  };
  binder_size_t sg_offset = 0;
  WriteBuffer buf = {
      .command = command,
      .sg_data = {
          .transaction_data = {
              .target = {.handle = target_handle},
              .code = code,
              .flags = flags,
              .data_size = sizeof(sg_buf_obj),
              .offsets_size = sizeof(sg_offset),
              .data = {.ptr = {
                           .buffer = reinterpret_cast<binder_uintptr_t>(&sg_buf_obj),
                           .offsets = reinterpret_cast<binder_uintptr_t>(&sg_offset),
                       }},
          },
          .buffers_size = (payload.size() + 7u) & ~7ull,
      },
  };
  return ReadUntil(binder_fd, WriteRead(binder_fd, &buf, sizeof(buf)), until);
}

// Sends a `BC_TRANSACTION_SG` with a single `BINDER_TYPE_PTR` scatter-gather payload and reads
// until `until`.
BinderReadResult SendSgTransaction(int binder_fd, uint32_t target_handle, uint32_t code,
                                   uint32_t flags, std::string_view payload,
                                   binder_driver_return_protocol until) {
  return SendSgCommand<SgTransactionWriteBuffer>(binder_fd, BC_TRANSACTION_SG, target_handle, code,
                                                 flags, payload, until);
}

// Sends a `BC_REPLY_SG` with a single `BINDER_TYPE_PTR` scatter-gather payload and reads until
// `BR_TRANSACTION_COMPLETE`.
BinderReadResult SendSgReply(int binder_fd, uint32_t code, std::string_view payload) {
  return SendSgCommand<SgReplyWriteBuffer>(binder_fd, BC_REPLY_SG, 0, code, 0, payload,
                                           BR_TRANSACTION_COMPLETE);
}

// Sends a duplicate `BC_REPLY` and verifies the server transaction stack is empty.
void ExpectDuplicateReplyEproto(int binder_fd, bool has_extended_error, uint32_t code) {
  auto dup = SendReply(binder_fd, code);
  ASSERT_TRUE(dup.Contains(BR_FAILED_REPLY));
  ExpectExtendedError(binder_fd, has_extended_error, BR_FAILED_REPLY, -EPROTO);
}

// Accepts a `BINDER_TYPE_BINDER` registration transaction from `StartThirdPartyHandleProvider`,
// acquires the resulting non-zero `BINDER_TYPE_HANDLE`, replies to unblock the provider, and
// returns the handle.
uint32_t AcceptRegisteredHandle(int server_fd) {
  auto req = ReadUntil(server_fd, BR_TRANSACTION);
  EXPECT_TRUE(req.Contains(BR_TRANSACTION));
  if (!req.Contains(BR_TRANSACTION) || req.transactions.size() != 1u) {
    EXPECT_EQ(req.transactions.size(), 1u);
    return 0;
  }
  const auto& txn = req.transactions[0];
  EXPECT_EQ(txn.code, kRegisterHandleCode);
  uint32_t registered_handle = 0;
  if (txn.data_size == sizeof(flat_binder_object) && txn.data.ptr.buffer != 0u) {
    flat_binder_object received = {};
    memcpy(&received, BinderPtrToVoid(txn.data.ptr.buffer), sizeof(received));
    EXPECT_EQ(received.hdr.type, static_cast<uint32_t>(BINDER_TYPE_HANDLE));
    if (received.hdr.type == static_cast<uint32_t>(BINDER_TYPE_HANDLE)) {
      EXPECT_NE(received.handle, 0u);
      registered_handle = received.handle;
      if (registered_handle != 0u) {
        AcquireBinderHandle(server_fd, registered_handle);
      }
    }
  } else {
    ADD_FAILURE() << "Unexpected registration payload size=" << txn.data_size
                  << " buffer=" << txn.data.ptr.buffer;
  }
  if (txn.data.ptr.buffer != 0u) {
    FreeBinderBuffer(server_fd, txn.data.ptr.buffer);
  }
  auto ack_res = SendReply(server_fd, kRegisterHandleCode);
  EXPECT_TRUE(ack_res.Contains(BR_TRANSACTION_COMPLETE));
  return registered_handle;
}

// Spawns a third-party process (`kReplyThirdPartyLabel`) from the test parent so its coordination
// pipes inherit `unconfined_t`, waits until it registers a local binder object with the context
// manager, and returns a `Poker` that callers `.poke()` on the normal path before
// `WaitForChildren()` (or an invalid `Poker` if registration failed).
[[nodiscard]] test_helper::Poker StartThirdPartyHandleProvider(test_helper::ForkHelper& fork_helper,
                                                               std::string_view binder_dir) {
  test_helper::Rendezvous registered = test_helper::MakeRendezvous();
  test_helper::Rendezvous done = test_helper::MakeRendezvous();
  RunInForkedProcessWithLabel(
      fork_helper, kReplyThirdPartyLabel,
      [binder_dir, registered = std::move(registered.poker),
       done = std::move(done.holder)] mutable {
        auto fd_and_mapping = OpenBinderAndMap(binder_dir);
        ASSERT_TRUE(fd_and_mapping.fd_);
        ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

        binder_size_t offset = 0;
        auto res =
            SendTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, kRegisterHandleCode, 0,
                            &kLocalObject, sizeof(kLocalObject), &offset, sizeof(offset), BR_REPLY);
        ASSERT_TRUE(res.Contains(BR_REPLY));
        registered.poke();
        done.hold();
      });
  registered.holder.hold();
  if (::testing::Test::HasFailure()) {
    return test_helper::Poker();
  }
  return std::move(done.poker);
}

// Makes the current process register itself as a Binder context manager,
// then reads in an infinite loop any messages and transactions that arrive.
// Incoming transactions are given empty replies but if future tests need more
// sophisticated behavior that will be fine too.
void ContextManagerLoop(std::string_view dir, test_helper::Poker ready) {
  auto fd_and_mapping = OpenBinderAndMap(dir);
  ASSERT_TRUE(fd_and_mapping.fd_);
  ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

  // Register itself as the context manager
  ASSERT_THAT(ioctl(fd_and_mapping.fd_.get(), BINDER_SET_CONTEXT_MGR, 0), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(EnterLooper(fd_and_mapping.fd_));

  ready.poke();

  while (true) {
    std::array<uint8_t, kReadBufferSize> read_buffer = {};
    struct binder_write_read write_read = {
        .read_size = sizeof(read_buffer),
        .read_consumed = 0,
        .read_buffer = (binder_uintptr_t)read_buffer.data(),
    };
    ASSERT_THAT(ioctl(fd_and_mapping.fd_.get(), BINDER_WRITE_READ, &write_read), SyscallSucceeds());

    binder_uintptr_t cursor = (binder_uintptr_t)read_buffer.data();
    binder_uintptr_t limit = cursor + write_read.read_consumed;
    while (cursor < limit) {
      binder_driver_return_protocol returned = *(binder_driver_return_protocol*)(cursor);
      cursor += sizeof(binder_driver_return_protocol);

      switch (returned) {
        case BR_NOOP:
        case BR_TRANSACTION_COMPLETE:
          break;
        case BR_INCREFS:
        case BR_ACQUIRE:
        case BR_RELEASE:
        case BR_DECREFS:
          cursor += sizeof(struct binder_ptr_cookie);
          break;
        case BR_TRANSACTION: {
          struct binder_transaction_data& transaction_data =
              *(struct binder_transaction_data*)cursor;

          ReplyWriteBuffer reply_write_buffer = {.command = BC_REPLY,
                                                 .data = {
                                                     .target = {.ptr = 0},
                                                     .cookie = transaction_data.cookie,
                                                     .code = transaction_data.code,
                                                 }};
          struct binder_write_read reply_write_read = {
              .write_size = sizeof(reply_write_buffer),
              .write_consumed = 0,
              .write_buffer = (binder_uintptr_t)&reply_write_buffer,
          };

          ASSERT_THAT(ioctl(fd_and_mapping.fd_.get(), BINDER_WRITE_READ, &reply_write_read),
                      SyscallSucceeds());

          cursor += sizeof(transaction_data);
          break;
        }
        case BR_REPLY:
        case BR_DEAD_BINDER:
        case BR_FAILED_REPLY:
        case BR_DEAD_REPLY:
        case BR_ERROR:
        default:
          FAIL() << "Unexpected \"returned\" value " << returned << "!";
      }
    }
  }
}

// Starts a context manager process and waits until it enters the binder looper.
// Returns a value that on destruction kills the process.
auto ScopedContextManagerProcess(
    std::string_view dir,
    std::string_view label = "test_u:test_r:test_binder_context_manager_t:s0") {
  test_helper::Rendezvous ready = test_helper::MakeRendezvous();
  auto fork_helper = std::make_unique<test_helper::ForkHelper>();
  fork_helper->OnlyWaitForForkedChildren();
  fork_helper->KillChildrenOnDestroy();
  pid_t pid = RunInForkedProcessWithLabel(*fork_helper, label,
                                          [dir, ready = std::move(ready.poker)]() mutable {
                                            ContextManagerLoop(dir, std::move(ready));
                                          });
  if (pid > 0) {
    ready.holder.hold();
  }
  return fork_helper;
}

class BinderTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ASSERT_THAT(mount(nullptr, temp_dir_.path().c_str(), "binder", 0, nullptr), SyscallSucceeds());
    has_extended_error_ = HasExtendedErrorFeature(temp_dir_.path());
  }

  void TearDown() override {
    // TODO: https://fxbug.dev/443944960 - `ASSERT_THAT` this `umount` `SyscallSucceeds()`.
    umount(temp_dir_.path().c_str());
  }

  bool has_extended_error() const { return has_extended_error_; }

  // Forks a context manager running under `label`, registers it with `cm_flags`, enters the binder
  // looper, waits until ready, and runs `serve(binder_fd)` in the child process. Returns the
  // child PID.
  template <typename F>
  pid_t ForkContextManagerWithLabel(test_helper::ForkHelper& fork_helper, std::string_view label,
                                    uint32_t cm_flags, F&& serve) {
    test_helper::Rendezvous ready = test_helper::MakeRendezvous();
    pid_t pid = RunInForkedProcessWithLabel(
        fork_helper, label,
        [this, cm_flags, ready = std::move(ready.poker), serve = std::forward<F>(serve)] mutable {
          auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
          ASSERT_TRUE(fd_and_mapping.fd_);
          ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());
          struct flat_binder_object cm = {.flags = cm_flags};
          ASSERT_THAT(ioctl(fd_and_mapping.fd_.get(), BINDER_SET_CONTEXT_MGR_EXT, &cm),
                      SyscallSucceeds());
          ASSERT_NO_FATAL_FAILURE(EnterLooper(fd_and_mapping.fd_));
          ready.poke();
          serve(fd_and_mapping.fd_);
        });
    if (pid > 0) {
      ready.holder.hold();
    }
    return pid;
  }

  test_helper::ScopedTempDir temp_dir_;

  // Runs a domain transition test fixture where:
  // 1. A target process starts as `test_binder_service_manager_t`, opens `/dev/binder`,
  //    registers as the context manager (accepting FDs), and then transitions its security
  //    domain to `test_binder_service_provider_t`.
  // 2. A client process runs as `test_binder_target_domain_transition_client_t`, opens
  //    `/dev/binder`, and executes `client_behavior` with its binder descriptor.
  //
  // The policy allows `test_binder_target_domain_transition_client_t` to interact with
  // `test_binder_service_manager_t` but disallows interacting with
  // `test_binder_service_provider_t`. This allows verifying that binder operations evaluate
  // permissions against the target's open-time cached credentials rather than its post-transition
  // credentials.
  template <typename F>
  void RunTargetDomainTransitionTest(F&& client_behavior) {
    auto enforce = ScopedEnforcement::SetEnforcing();

    const char* kTargetInitialLabel = "test_u:test_r:test_binder_service_manager_t:s0";
    const char* kTargetPostTransitionLabel = "test_u:test_r:test_binder_service_provider_t:s0";
    const char* kClientLabel = "test_u:test_r:test_binder_target_domain_transition_client_t:s0";

    test_helper::Rendezvous ready = test_helper::MakeRendezvous();
    test_helper::Rendezvous done = test_helper::MakeRendezvous();
    test_helper::ForkHelper target_fork_helper;

    RunInForkedProcessWithLabel(
        target_fork_helper, kTargetInitialLabel,
        [&, ready_poker = std::move(ready.poker), done_holder = std::move(done.holder)]() mutable {
          auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
          ASSERT_TRUE(fd_and_mapping.fd_);
          ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());
          struct flat_binder_object obj = {
              .flags = FLAT_BINDER_FLAG_ACCEPTS_FDS,
          };
          ASSERT_THAT(ioctl(fd_and_mapping.fd_.get(), BINDER_SET_CONTEXT_MGR_EXT, &obj),
                      SyscallSucceeds());
          ASSERT_TRUE(WriteTaskAttr("current", kTargetPostTransitionLabel).is_ok());

          ready_poker.poke();
          done_holder.hold();
        });

    ready.holder.hold();
    auto cleanup = fit::defer([&] { done.poker.poke(); });

    ASSERT_TRUE(RunSubprocessAs(kClientLabel, [&] {
      auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
      ASSERT_TRUE(fd_and_mapping.fd_);
      ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());
      client_behavior(fd_and_mapping.fd_.get());
    }));
  }

 private:
  bool has_extended_error_ = false;
};

// Test opening binder from the default domain.
TEST_F(BinderTest, OpenBinderNoTestDomain) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  fbl::unique_fd binder = OpenBinder(temp_dir_.path());
  EXPECT_TRUE(binder) << strerror(errno);
}

// Test opening binder from the test domain.
TEST_F(BinderTest, OpenBinderWithTestDomain) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  ASSERT_TRUE(RunSubprocessAs("test_u:test_r:test_binder_open_t:s0", [&] {
    fbl::unique_fd binder = OpenBinder(temp_dir_.path());
    EXPECT_TRUE(binder) << strerror(errno);
  }));
}

class ContextManagerPermission : public BinderTest,
                                 public testing::WithParamInterface<std::string_view> {};

// Test becoming the service manager with and without the `set_context_mgr` permission.
TEST_P(ContextManagerPermission, BecomeServiceManager) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const auto label = ContextManagerPermission::GetParam();
  bool expect_success = !cpp23::contains(label, "_no_");
  ASSERT_TRUE(RunSubprocessAs(label, [&] {
    fbl::unique_fd binder = OpenBinder(temp_dir_.path());
    EXPECT_TRUE(binder) << strerror(errno);
    EXPECT_THAT(ioctl(binder.get(), BINDER_SET_CONTEXT_MGR, 0),
                SyscallSucceedsOrFailsWithErrno(expect_success, EACCES));
  }));
}

const auto kContextManagerPermissionValues =
    ::testing::Values("test_u:test_r:test_binder_context_manager_t:s0",
                      "test_u:test_r:test_binder_no_context_manager_t:s0");
INSTANTIATE_TEST_SUITE_P(BinderTest, ContextManagerPermission, kContextManagerPermissionValues);

class CallPermission : public BinderTest, public testing::WithParamInterface<std::string_view> {};

// Test doing a binder call with and without the `call` permission.
TEST_P(CallPermission, DoCall) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  std::string_view label = CallPermission::GetParam();
  bool expect_success = !cpp23::contains(label, "_no_");

  auto context_manager = ScopedContextManagerProcess(temp_dir_.path());

  ASSERT_TRUE(RunSubprocessAs(label, [&] {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

    TransactionWriteBuffer transaction_payload = {
        .command = BC_TRANSACTION,
        .data = {
            .target = {
                .handle = kServiceManagerHandle,
            },
        },
    };

    struct binder_write_read payload = {};
    payload.write_buffer = (binder_uintptr_t)&transaction_payload;
    payload.write_size = sizeof(TransactionWriteBuffer);

    std::vector<binder_driver_return_protocol> returns;
    while (returns.empty() || (returns.back() != BR_REPLY && returns.back() != BR_FAILED_REPLY)) {
      std::array<uint8_t, kReadBufferSize> read_buffer = {};
      payload.read_size = sizeof(read_buffer);
      payload.read_buffer = (binder_uintptr_t)read_buffer.data();
      payload.read_consumed = 0;

      ASSERT_THAT(ioctl(fd_and_mapping.fd_.get(), BINDER_WRITE_READ, &payload), SyscallSucceeds());
      ParsedMessage message =
          ParseMessage((binder_uintptr_t)read_buffer.data(), payload.read_consumed);
      returns.insert(returns.end(), message.returns_.begin(), message.returns_.end());
    }
    if (expect_success) {
      ASSERT_THAT(returns, ::testing::ElementsAre(BR_TRANSACTION_COMPLETE, BR_REPLY));
      ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_OK, 0);
    } else {
      ASSERT_THAT(returns, ::testing::ElementsAre(BR_FAILED_REPLY));
      ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_FAILED_REPLY, -EPERM);
    }
  }));
}

const auto kCallPermissionValues = ::testing::Values(
    "test_u:test_r:test_binder_ioctl_call_t:s0", "test_u:test_r:test_binder_ioctl_no_call_t:s0");
INSTANTIATE_TEST_SUITE_P(BinderTest, CallPermission, kCallPermissionValues);

class Impersonation
    : public BinderTest,
      public testing::WithParamInterface<std::tuple<std::string_view, std::string_view>> {};

TEST_P(Impersonation, ImpersonateViaTransition) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  auto& [pretransition_label, posttransition_label] = Impersonation::GetParam();
  bool expect_success = cpp23::contains(pretransition_label, "_allow_") &&
                        cpp23::contains(posttransition_label, "_allow_");

  auto context_manager = ScopedContextManagerProcess(
      temp_dir_.path(), "test_u:test_r:test_binder_service_manager_t:s0");

  ASSERT_TRUE(RunSubprocessAs(pretransition_label, [&]() {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

    auto transition_result = WriteTaskAttr("current", posttransition_label);
    ASSERT_TRUE(transition_result.is_ok()) << "Failed to transition to \"" << posttransition_label
                                           << "\" with error " << transition_result.error_value();

    std::string_view hello = "Hello!";
    TransactionWriteBuffer hello_write_buffer = {
        .command = BC_TRANSACTION,
        .data = {
            .target = {
                .handle = kServiceManagerHandle,
            },
            .cookie = 0,
            .code = 0,
            .flags = 0,
            .data_size = hello.size(),
            .offsets_size = 0,
            .data = {
                .ptr = {
                    .buffer = (binder_uintptr_t)hello.data(),
                    .offsets = (binder_uintptr_t) nullptr,
                },
            },
        },
    };
    struct binder_write_read hello_write_read = {
        .write_size = sizeof(hello_write_buffer),
        .write_consumed = 0,
        .write_buffer = (binder_uintptr_t)&hello_write_buffer,
    };

    ASSERT_THAT(ioctl(fd_and_mapping.fd_.get(), BINDER_WRITE_READ, &hello_write_read),
                SyscallSucceeds());

    bool br_reply_observed = false;
    bool br_transaction_complete_observed = false;
    bool br_failed_reply_observed = false;
    auto transaction_succeeded = [&] {
      return br_reply_observed && br_transaction_complete_observed;
    };
    auto transaction_failed = [&] { return br_failed_reply_observed; };

    while (!transaction_failed() && !transaction_succeeded()) {
      std::array<uint8_t, kReadBufferSize> read_buffer = {};
      struct binder_write_read drain_write_read = {
          .read_size = sizeof(read_buffer),
          .read_consumed = 0,
          .read_buffer = (binder_uintptr_t)read_buffer.data(),
      };
      ASSERT_THAT(ioctl(fd_and_mapping.fd_.get(), BINDER_WRITE_READ, &drain_write_read),
                  SyscallSucceeds());

      ParsedMessage message =
          ParseMessage((binder_uintptr_t)read_buffer.data(), drain_write_read.read_consumed);
      for (auto returned : message.returns_) {
        switch (returned) {
          case BR_NOOP:
          case BR_INCREFS:
          case BR_ACQUIRE:
          case BR_RELEASE:
          case BR_DECREFS:
          case BR_TRANSACTION:
            break;
          case BR_TRANSACTION_COMPLETE:
            br_transaction_complete_observed = true;
            break;
          case BR_REPLY:
            br_reply_observed = true;
            break;
          case BR_FAILED_REPLY:
            br_failed_reply_observed = true;
            break;
          case BR_DEAD_BINDER:
          case BR_DEAD_REPLY:
          case BR_ERROR:
          default:
            FAIL() << "Unexpected \"returned\" value " << returned << "!";
        }
      }
    }
    ASSERT_TRUE(expect_success ? br_reply_observed : br_failed_reply_observed);
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(),
                        expect_success ? BR_OK : BR_FAILED_REPLY, expect_success ? 0 : -EPERM);
  }));
}

const auto kImpersonatePermissionValues = ::testing::Combine(
    ::testing::Values("test_u:test_r:test_binder_impersonation_allow_call_pretransition_t:s0",
                      "test_u:test_r:test_binder_impersonation_deny_call_pretransition_t:s0"),
    ::testing::Values(
        "test_u:test_r:test_binder_impersonation_allow_impersonate_posttransition_t:s0",
        "test_u:test_r:test_binder_impersonation_deny_impersonate_posttransition_t:s0"));
INSTANTIATE_TEST_SUITE_P(BinderTest, Impersonation, kImpersonatePermissionValues);

// Sends a one-way transaction and reads driver return protocol commands until completion or
// failure, handling intermediate commands (such as `BR_INCREFS`/`BR_ACQUIRE` emitted on Linux when
// introducing a local binder node).
//
// Returns:
// - `true` if `BR_TRANSACTION_COMPLETE` is observed, indicating the transaction was authorized
//   and queued.
// - `false` if `BR_FAILED_REPLY` is observed (e.g. permission denied), `ioctl` fails, or the
//   driver returns no further data without completing.
bool SendOneWayTransaction(int binder_fd, const TransactionWriteBuffer& transaction) {
  struct binder_write_read bwr = {
      .write_size = sizeof(transaction),
      .write_consumed = 0,
      .write_buffer = (binder_uintptr_t)&transaction,
  };
  while (true) {
    std::array<uint8_t, kReadBufferSize> read_buffer = {};
    bwr.read_size = sizeof(read_buffer);
    bwr.read_consumed = 0;
    bwr.read_buffer = (binder_uintptr_t)read_buffer.data();

    if (ioctl(binder_fd, BINDER_WRITE_READ, &bwr) < 0) {
      return false;
    }
    bwr.write_size = 0;
    bwr.write_consumed = 0;
    bwr.write_buffer = 0;

    ParsedMessage message = ParseMessage((binder_uintptr_t)read_buffer.data(), bwr.read_consumed);
    for (auto ret : message.returns_) {
      if (ret == BR_TRANSACTION_COMPLETE) {
        return true;
      }
      if (ret == BR_FAILED_REPLY) {
        return false;
      }
    }
    if (bwr.read_consumed == 0) {
      return false;
    }
  }
}

template <typename T>
TransactionWriteBuffer MakeOneWayObjectTransaction(const T& object, binder_size_t* offset) {
  *offset = 0;
  return {
      .command = BC_TRANSACTION,
      .data = {
          .target = {.handle = kServiceManagerHandle},
          .flags = TF_ONE_WAY | TF_ACCEPT_FDS,
          .data_size = sizeof(T),
          .offsets_size = sizeof(binder_size_t),
          .data = {.ptr = {
                       .buffer = (binder_uintptr_t)&object,
                       .offsets = (binder_uintptr_t)offset,
                   }},
      },
  };
}

// Verifies that binder transactions evaluate permissions against the target's
// cached credentials recorded when `/dev/binder` was opened.
// Even if the target process transitions to a different security domain after opening
// `/dev/binder`, subsequent transactions to it continue to be authorized against the target's
// cached open-time domain.
TEST_F(BinderTest, TargetUsesCachedSid) {
  RunTargetDomainTransitionTest([&](int binder_fd) {
    TransactionWriteBuffer transaction_payload = {
        .command = BC_TRANSACTION,
        .data = {
            .target = {.handle = kServiceManagerHandle},
            .flags = TF_ONE_WAY,
        },
    };
    EXPECT_TRUE(SendOneWayTransaction(binder_fd, transaction_payload));
  });
}

// Verifies that security checks on binder transfers are made against the credentials held when
// /dev/binder was opened, rather than the target task's current credentials at time of send or
// receipt.
TEST_F(BinderTest, TargetUsesCachedSidTransferBinder) {
  RunTargetDomainTransitionTest([&](int binder_fd) {
    struct flat_binder_object binder_object = {
        .hdr = {.type = BINDER_TYPE_BINDER},
        .flags = 0x7f | FLAT_BINDER_FLAG_ACCEPTS_FDS,
    };
    binder_size_t offset = 0;
    auto transaction_payload = MakeOneWayObjectTransaction(binder_object, &offset);
    EXPECT_TRUE(SendOneWayTransaction(binder_fd, transaction_payload));
  });
}

// Verifies that security checks on file-descriptor transfers are made against the credentials held
// when /dev/binder was opened, rather than the target task's current credentials at time of send or
// receipt.
TEST_F(BinderTest, TargetUsesCachedSidTransferFile) {
  test_helper::ScopedTempDir file_temp_dir;
  std::string file_path = file_temp_dir.path() + "/test_file";

  RunTargetDomainTransitionTest([&](int binder_fd) {
    fbl::unique_fd fd_to_send(open(file_path.c_str(), O_CREAT | O_RDWR, 0600));
    ASSERT_TRUE(fd_to_send) << strerror(errno);

    struct binder_fd_object fd_object = {
        .hdr = {.type = BINDER_TYPE_FD},
        .pad_flags = 0x7f | FLAT_BINDER_FLAG_ACCEPTS_FDS,
        .fd = static_cast<uint32_t>(fd_to_send.get()),
    };
    binder_size_t offset = 0;
    auto transaction_payload = MakeOneWayObjectTransaction(fd_object, &offset);
    EXPECT_TRUE(SendOneWayTransaction(binder_fd, transaction_payload));
  });
}

// Verifies that cross-domain `BC_REPLY` and `BC_REPLY_SG` after a same-thread domain transition
// succeed without `binder { impersonate }` or `binder { call }`, deliver full payloads, and pop
// the server transaction stack, while `BC_TRANSACTION` on the same FD still enforces `impersonate`
// (`-EPERM`).
TEST_F(BinderTest, CrossDomainReplySucceedsWithoutImpersonate) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  static constexpr uint32_t kPlainReplyCode = 111;
  static constexpr uint32_t kSgReplyCode = 222;
  static constexpr uint32_t kControlCode = 223;
  static constexpr std::string_view kPlainReplyPayload = "cross_domain_reply";
  static constexpr std::string_view kSgReplyPayload = "sg_reply_payload";

  test_helper::ForkHelper helper_forks;
  helper_forks.OnlyWaitForForkedChildren();
  helper_forks.KillChildrenOnDestroy();

  pid_t server_pid = ForkContextManagerWithLabel(
      helper_forks, kReplyServerOpenLabel, 0, [this](const fbl::unique_fd& binder) {
        uint32_t third_party_handle = AcceptRegisteredHandle(binder.get());
        ASSERT_NE(third_party_handle, 0u);

        // 1. Receive first request, transition to a domain lacking `impersonate` and `call`, and
        // send a plain `BC_REPLY`.
        auto req1 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_TRUE(req1.Contains(BR_TRANSACTION));
        ASSERT_EQ(req1.transactions.size(), 1u);
        EXPECT_EQ(req1.transactions[0].code, kPlainReplyCode);
        FreeBinderBuffer(binder, req1.transactions[0].data.ptr.buffer);

        ASSERT_THAT(WriteTaskAttr("current", kReplyDenyImpersonateLabel), SyscallResultIsOk());

        auto r1 = SendReply(binder.get(), kPlainReplyCode, kPlainReplyPayload.data(),
                            kPlainReplyPayload.size());
        ASSERT_TRUE(r1.Contains(BR_TRANSACTION_COMPLETE));
        ExpectExtendedError(binder, has_extended_error(), BR_OK, 0);
        ASSERT_NO_FATAL_FAILURE(
            ExpectDuplicateReplyEproto(binder.get(), has_extended_error(), kPlainReplyCode));

        // 2. Receive second request while still transitioned and send `BC_REPLY_SG`.
        auto req2 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_TRUE(req2.Contains(BR_TRANSACTION));
        ASSERT_EQ(req2.transactions.size(), 1u);
        EXPECT_EQ(req2.transactions[0].code, kSgReplyCode);
        FreeBinderBuffer(binder, req2.transactions[0].data.ptr.buffer);

        auto r2 = SendSgReply(binder.get(), kSgReplyCode, kSgReplyPayload);
        ASSERT_TRUE(r2.Contains(BR_TRANSACTION_COMPLETE));
        ExpectExtendedError(binder, has_extended_error(), BR_OK, 0);
        ASSERT_NO_FATAL_FAILURE(
            ExpectDuplicateReplyEproto(binder.get(), has_extended_error(), kSgReplyCode));

        // 3. Control check on the same FD: `BC_TRANSACTION` targeting another process still
        // enforces `binder { impersonate }` and reports `-EPERM`.
        auto ctrl = SendEmptyTransaction(binder.get(), third_party_handle, kControlCode, TF_ONE_WAY,
                                         BR_TRANSACTION_COMPLETE);
        ASSERT_TRUE(ctrl.Contains(BR_FAILED_REPLY));
        ExpectExtendedError(binder, has_extended_error(), BR_FAILED_REPLY, -EPERM);
      });
  ASSERT_GT(server_pid, 0);
  ASSERT_FALSE(HasFailure());

  test_helper::Poker stop_p3 = StartThirdPartyHandleProvider(helper_forks, temp_dir_.path());
  ASSERT_TRUE(stop_p3);

  ASSERT_TRUE(RunSubprocessAs(kReplyClientLabel, [&] {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

    auto res1 = SendEmptyTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle,
                                     kPlainReplyCode, 0, BR_REPLY);
    ASSERT_TRUE(res1.Contains(BR_TRANSACTION_COMPLETE));
    ASSERT_TRUE(res1.Contains(BR_REPLY));
    ASSERT_EQ(res1.transactions.size(), 1u);
    EXPECT_EQ(res1.transactions[0].code, kPlainReplyCode);
    ASSERT_EQ(res1.transactions[0].data_size, kPlainReplyPayload.size());
    ASSERT_NE(res1.transactions[0].data.ptr.buffer, 0u);
    EXPECT_EQ(std::string_view(BinderPtrToChar(res1.transactions[0].data.ptr.buffer),
                               res1.transactions[0].data_size),
              kPlainReplyPayload);
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_OK, 0);
    FreeBinderBuffer(fd_and_mapping.fd_, res1.transactions[0].data.ptr.buffer);

    auto res2 = SendEmptyTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, kSgReplyCode,
                                     0, BR_REPLY);
    ASSERT_TRUE(res2.Contains(BR_TRANSACTION_COMPLETE));
    ASSERT_TRUE(res2.Contains(BR_REPLY));
    ASSERT_EQ(res2.transactions.size(), 1u);
    EXPECT_EQ(res2.transactions[0].code, kSgReplyCode);
    ASSERT_EQ(res2.transactions[0].data_size, sizeof(binder_buffer_object));
    ASSERT_NE(res2.transactions[0].data.ptr.buffer, 0u);
    binder_buffer_object received_sg = {};
    memcpy(&received_sg, BinderPtrToVoid(res2.transactions[0].data.ptr.buffer),
           sizeof(received_sg));
    ASSERT_EQ(received_sg.hdr.type, static_cast<uint32_t>(BINDER_TYPE_PTR));
    ASSERT_EQ(received_sg.length, kSgReplyPayload.size());
    const binder_uintptr_t map_start = fd_and_mapping.mapping_.value().address();
    ASSERT_GE(received_sg.buffer, map_start);
    ASSERT_LE(received_sg.buffer - map_start, kBinderMMapSize - received_sg.length);
    EXPECT_EQ(std::string_view(BinderPtrToChar(received_sg.buffer), received_sg.length),
              kSgReplyPayload);
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_OK, 0);
    FreeBinderBuffer(fd_and_mapping.fd_, res2.transactions[0].data.ptr.buffer);
  }));

  ASSERT_TRUE(helper_forks.WaitForChild(server_pid).determined_result);
  stop_p3.poke();
  ASSERT_TRUE(helper_forks.WaitForChildren());
}

// Verifies that both `BC_TRANSACTION_SG` and `TF_ONE_WAY` `BC_TRANSACTION` enforce
// `binder { impersonate }` and fail before queuing with `BR_FAILED_REPLY`, `ee.param == -EPERM`,
// and no `BR_TRANSACTION_COMPLETE`.
TEST_F(BinderTest, ImpersonateDeniedTransactionSgAndOneway) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  static constexpr uint32_t kSgDeniedCode = 1;
  static constexpr uint32_t kOnewayDeniedCode = 2;

  auto context_manager = ScopedContextManagerProcess(
      temp_dir_.path(), "test_u:test_r:test_binder_service_manager_t:s0");

  ASSERT_TRUE(RunSubprocessAs(kImpersonationAllowCallPreLabel, [&] {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

    ASSERT_THAT(WriteTaskAttr("current", kImpersonationDenyImpersonatePostLabel),
                SyscallResultIsOk());

    // 1. `BC_TRANSACTION_SG` with a scatter-gather buffer denied with `-EPERM`.
    auto sg_res = SendSgTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, kSgDeniedCode,
                                    0, "sg_denied", BR_REPLY);
    ASSERT_TRUE(sg_res.Contains(BR_FAILED_REPLY));
    ASSERT_FALSE(sg_res.Contains(BR_TRANSACTION_COMPLETE));
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_FAILED_REPLY, -EPERM);

    // 2. `TF_ONE_WAY` `BC_TRANSACTION` denied with `-EPERM`.
    auto oneway_res = SendEmptyTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle,
                                           kOnewayDeniedCode, TF_ONE_WAY, BR_TRANSACTION_COMPLETE);
    ASSERT_TRUE(oneway_res.Contains(BR_FAILED_REPLY));
    ASSERT_FALSE(oneway_res.Contains(BR_TRANSACTION_COMPLETE));
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_FAILED_REPLY, -EPERM);
  }));
}

// Verifies that `FLAT_BINDER_FLAG_TXN_SECURITY_CTX` (`BR_TRANSACTION_SEC_CTX`) delivers the
// sender's open-time binder process security context under impersonation rather than the calling
// task's post-transition domain.
TEST_F(BinderTest, TxnSecurityCtxUsesOpenTimeDomainUnderImpersonation) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  static constexpr uint32_t kSecCtxCode = 1;

  test_helper::ForkHelper server_fork;
  server_fork.OnlyWaitForForkedChildren();
  server_fork.KillChildrenOnDestroy();

  pid_t server_pid = ForkContextManagerWithLabel(
      server_fork, "test_u:test_r:test_binder_service_manager_t:s0",
      FLAT_BINDER_FLAG_TXN_SECURITY_CTX, [](const fbl::unique_fd& binder) {
        auto req = ReadUntil(binder, {BR_TRANSACTION_SEC_CTX, BR_TRANSACTION});
        ASSERT_TRUE(req.Contains(BR_TRANSACTION_SEC_CTX));
        ASSERT_EQ(req.secctx_transactions.size(), 1u);
        const auto& secctx_txn = req.secctx_transactions[0];
        EXPECT_EQ(secctx_txn.transaction_data.code, kSecCtxCode);
        ASSERT_NE(secctx_txn.secctx, 0u);
        EXPECT_EQ(std::string_view(BinderPtrToChar(secctx_txn.secctx)),
                  kImpersonationAllowCallPreLabel);
        FreeBinderBuffer(binder, secctx_txn.transaction_data.data.ptr.buffer);

        auto rep_res = SendReply(binder.get(), kSecCtxCode);
        ASSERT_TRUE(rep_res.Contains(BR_TRANSACTION_COMPLETE));
      });
  ASSERT_GT(server_pid, 0);
  ASSERT_FALSE(HasFailure());

  ASSERT_TRUE(RunSubprocessAs(kImpersonationAllowCallPreLabel, [&] {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());
    ASSERT_THAT(WriteTaskAttr("current", kImpersonationAllowImpersonatePostLabel),
                SyscallResultIsOk());

    auto res = SendEmptyTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, kSecCtxCode, 0,
                                    BR_REPLY);
    ASSERT_TRUE(res.Contains(BR_TRANSACTION_COMPLETE));
    ASSERT_TRUE(res.Contains(BR_REPLY));
    ASSERT_EQ(res.transactions.size(), 1u);
    ASSERT_NE(res.transactions[0].data.ptr.buffer, 0u);
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_OK, 0);
    FreeBinderBuffer(fd_and_mapping.fd_, res.transactions[0].data.ptr.buffer);
  }));

  ASSERT_TRUE(server_fork.WaitForChildren());
}

// Verifies that `BC_REPLY` carrying `BINDER_TYPE_BINDER`, real registered `BINDER_TYPE_HANDLE`,
// and `BINDER_TYPE_FD` after transitioning to a domain lacking `impersonate`, `call`, and
// `transfer` emits zero `impersonate` checks. `binder { transfer }` checks the sender's open-time
// binder credentials, whereas `fd { use }` checks the receiver's open-time binder credentials
// against the transferred file's open-time label (which matches the sender's open-time domain here
// because the file was opened before transitioning).
TEST_F(BinderTest, CrossDomainReplyTransfersObjectsAndFdAfterTransition) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  static constexpr std::string_view kFdContent = "reply_fd_payload";
  test_helper::ScopedTempDir file_dir;
  std::string file_path = file_dir.path() + "/reply_file";

  test_helper::ForkHelper helper_forks;
  helper_forks.OnlyWaitForForkedChildren();
  helper_forks.KillChildrenOnDestroy();

  pid_t server_pid = ForkContextManagerWithLabel(
      helper_forks, kReplyServerOpenLabel, 0, [this, file_path](const fbl::unique_fd& binder) {
        // Acquire a real non-zero handle from the third-party process and open the file while
        // still in `kReplyServerOpenLabel` so the file's open-time label matches the open domain.
        uint32_t third_party_handle = AcceptRegisteredHandle(binder.get());
        ASSERT_NE(third_party_handle, 0u);
        fbl::unique_fd file_fd = CreateTempFileWithContent(file_path, kFdContent);
        ASSERT_TRUE(file_fd);

        // Transition to `kReplyDenyImpersonateLabel` (`neverallow impersonate` over open domain,
        // `neverallow call/transfer` to client) before sending all three replies.
        ASSERT_THAT(WriteTaskAttr("current", kReplyDenyImpersonateLabel), SyscallResultIsOk());

        // 1. Reply carrying two `BINDER_TYPE_BINDER` objects (0 `impersonate`, 2 `transfer`).
        auto req1 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_TRUE(req1.Contains(BR_TRANSACTION));
        ASSERT_EQ(req1.transactions.size(), 1u);
        EXPECT_EQ(req1.transactions[0].code, 1u);
        FreeBinderBuffer(binder, req1.transactions[0].data.ptr.buffer);

        const std::array<flat_binder_object, 2> two_binders = {{
            MakeLocalBinderObject(0x3000, 0x3001),
            MakeLocalBinderObject(0x4000, 0x4001),
        }};
        auto r1 = SendReply(binder.get(), 1, two_binders.data(), sizeof(two_binders),
                            kTwoObjectOffsets.data(), sizeof(kTwoObjectOffsets));
        ASSERT_TRUE(r1.Contains(BR_TRANSACTION_COMPLETE));

        // 2. Reply carrying two real registered `BINDER_TYPE_HANDLE` objects.
        auto req2 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_TRUE(req2.Contains(BR_TRANSACTION));
        ASSERT_EQ(req2.transactions.size(), 1u);
        EXPECT_EQ(req2.transactions[0].code, 2u);
        FreeBinderBuffer(binder, req2.transactions[0].data.ptr.buffer);

        const std::array<flat_binder_object, 2> two_handles = {{
            {
                .hdr = {.type = BINDER_TYPE_HANDLE},
                .flags = kLocalObject.flags,
                .handle = third_party_handle,
            },
            {
                .hdr = {.type = BINDER_TYPE_HANDLE},
                .flags = kLocalObject.flags,
                .handle = third_party_handle,
            },
        }};
        auto r2 = SendReply(binder.get(), 2, two_handles.data(), sizeof(two_handles),
                            kTwoObjectOffsets.data(), sizeof(kTwoObjectOffsets));
        ASSERT_TRUE(r2.Contains(BR_TRANSACTION_COMPLETE));

        // 3. Reply carrying `BINDER_TYPE_BINDER`, `BINDER_TYPE_HANDLE`, and `BINDER_TYPE_FD`.
        auto req3 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_TRUE(req3.Contains(BR_TRANSACTION));
        ASSERT_EQ(req3.transactions.size(), 1u);
        EXPECT_EQ(req3.transactions[0].code, 3u);
        FreeBinderBuffer(binder, req3.transactions[0].data.ptr.buffer);

        const TwoObjectsAndFdPayload mixed = {
            .obj1 = MakeLocalBinderObject(0x5000, 0x5001),
            .obj2 = {
                .hdr = {.type = BINDER_TYPE_HANDLE},
                .flags = kLocalObject.flags,
                .handle = third_party_handle,
            },
            .fd_obj = {
                .hdr = {.type = BINDER_TYPE_FD},
                .pad_flags = kLocalObject.flags,
                .fd = static_cast<uint32_t>(file_fd.get()),
            },
        };
        auto r3 = SendReply(binder.get(), 3, &mixed, sizeof(mixed), kTwoObjectsAndFdOffsets.data(),
                            sizeof(kTwoObjectsAndFdOffsets));
        ASSERT_TRUE(r3.Contains(BR_TRANSACTION_COMPLETE));
        ExpectExtendedError(binder, has_extended_error(), BR_OK, 0);
      });
  ASSERT_GT(server_pid, 0);
  ASSERT_FALSE(HasFailure());

  test_helper::Poker stop_p3 = StartThirdPartyHandleProvider(helper_forks, temp_dir_.path());
  ASSERT_TRUE(stop_p3);

  ASSERT_TRUE(RunSubprocessAs(kReplyClientLabel, [&] {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

    for (uint32_t code = 1; code <= 2; ++code) {
      auto res =
          SendEmptyTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, code, 0, BR_REPLY);
      ASSERT_TRUE(res.Contains(BR_REPLY));
      ASSERT_EQ(res.transactions.size(), 1u);
      ASSERT_NO_FATAL_FAILURE(ExpectTwoReceivedHandles(res.transactions[0]));
      FreeBinderBuffer(fd_and_mapping.fd_, res.transactions[0].data.ptr.buffer);
    }

    auto res3 = SendEmptyTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, 3,
                                     TF_ACCEPT_FDS, BR_REPLY);
    ASSERT_TRUE(res3.Contains(BR_REPLY));
    ASSERT_EQ(res3.transactions.size(), 1u);
    ASSERT_NO_FATAL_FAILURE(ExpectTwoReceivedHandlesAndFd(res3.transactions[0], kFdContent));
    FreeBinderBuffer(fd_and_mapping.fd_, res3.transactions[0].data.ptr.buffer);
  }));

  ASSERT_TRUE(helper_forks.WaitForChild(server_pid).determined_result);
  stop_p3.poke();
  ASSERT_TRUE(helper_forks.WaitForChildren());
}

// Verifies that `BC_TRANSACTION` carrying `BINDER_TYPE_BINDER`, real registered
// `BINDER_TYPE_HANDLE`, and `BINDER_TYPE_FD` under impersonation checks `impersonate` once per
// transaction without per-object impersonation checks. `binder { transfer }` checks the sender's
// open-time binder credentials, whereas `fd { use }` checks the receiver's open-time binder
// credentials against the transferred file's open-time label (the file is opened after
// transitioning, and the server holds `fd { use }` only on the post-transition domain).
TEST_F(BinderTest, TransactionTransfersObjectsAndFdUnderImpersonation) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  static constexpr uint32_t kFetchHandleCode = 400;
  static constexpr std::string_view kTxFdContent = "tx_fd_payload";
  test_helper::ScopedTempDir file_dir;
  std::string file_path = file_dir.path() + "/tx_file";

  test_helper::ForkHelper helper_forks;
  helper_forks.OnlyWaitForForkedChildren();
  helper_forks.KillChildrenOnDestroy();

  pid_t server_pid = ForkContextManagerWithLabel(
      helper_forks, kReplyServerOpenLabel, FLAT_BINDER_FLAG_ACCEPTS_FDS,
      [](const fbl::unique_fd& binder) {
        uint32_t third_party_handle = AcceptRegisteredHandle(binder.get());
        ASSERT_NE(third_party_handle, 0u);

        // Setup call: deliver `third_party_handle` to `kTxImpersonateOpenLabel` so the client
        // holds a real registered non-zero handle before transitioning.
        auto setup_req = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_TRUE(setup_req.Contains(BR_TRANSACTION));
        ASSERT_EQ(setup_req.transactions.size(), 1u);
        EXPECT_EQ(setup_req.transactions[0].code, kFetchHandleCode);
        FreeBinderBuffer(binder, setup_req.transactions[0].data.ptr.buffer);

        const flat_binder_object handle_obj = {
            .hdr = {.type = BINDER_TYPE_HANDLE},
            .flags = kLocalObject.flags,
            .handle = third_party_handle,
        };
        const binder_size_t offset = 0;
        auto sr = SendReply(binder.get(), kFetchHandleCode, &handle_obj, sizeof(handle_obj),
                            &offset, sizeof(offset));
        ASSERT_TRUE(sr.Contains(BR_TRANSACTION_COMPLETE));

        // 1. Receive impersonated transaction carrying two `BINDER_TYPE_BINDER` objects.
        auto req1 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_TRUE(req1.Contains(BR_TRANSACTION));
        ASSERT_EQ(req1.transactions.size(), 1u);
        EXPECT_EQ(req1.transactions[0].code, 1u);
        ASSERT_NO_FATAL_FAILURE(ExpectTwoReceivedHandles(req1.transactions[0]));
        FreeBinderBuffer(binder, req1.transactions[0].data.ptr.buffer);
        auto a1 = SendReply(binder.get(), 1);
        ASSERT_TRUE(a1.Contains(BR_TRANSACTION_COMPLETE));

        // 2. Receive impersonated transaction carrying two `BINDER_TYPE_HANDLE` objects and a
        // `BINDER_TYPE_FD`, verifying the transferred FD content.
        auto req2 = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_TRUE(req2.Contains(BR_TRANSACTION));
        ASSERT_EQ(req2.transactions.size(), 1u);
        EXPECT_EQ(req2.transactions[0].code, 2u);
        ASSERT_NO_FATAL_FAILURE(ExpectTwoReceivedHandlesAndFd(req2.transactions[0], kTxFdContent));
        FreeBinderBuffer(binder, req2.transactions[0].data.ptr.buffer);
        auto a2 = SendReply(binder.get(), 2);
        ASSERT_TRUE(a2.Contains(BR_TRANSACTION_COMPLETE));
      });
  ASSERT_GT(server_pid, 0);
  ASSERT_FALSE(HasFailure());

  test_helper::Poker stop_p3 = StartThirdPartyHandleProvider(helper_forks, temp_dir_.path());
  ASSERT_TRUE(stop_p3);

  ASSERT_TRUE(RunSubprocessAs(kTxImpersonateOpenLabel, [&] {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

    // Fetch real registered handle before transitioning.
    auto fetch_res = SendEmptyTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle,
                                          kFetchHandleCode, 0, BR_REPLY);
    ASSERT_TRUE(fetch_res.Contains(BR_REPLY));
    ASSERT_EQ(fetch_res.transactions.size(), 1u);
    ASSERT_EQ(fetch_res.transactions[0].data_size, sizeof(flat_binder_object));
    ASSERT_NE(fetch_res.transactions[0].data.ptr.buffer, 0u);
    flat_binder_object received_handle = {};
    memcpy(&received_handle, BinderPtrToVoid(fetch_res.transactions[0].data.ptr.buffer),
           sizeof(received_handle));
    ASSERT_EQ(received_handle.hdr.type, static_cast<uint32_t>(BINDER_TYPE_HANDLE));
    ASSERT_NE(received_handle.handle, 0u);
    uint32_t client_handle = received_handle.handle;
    AcquireBinderHandle(fd_and_mapping.fd_, client_handle);
    FreeBinderBuffer(fd_and_mapping.fd_, fetch_res.transactions[0].data.ptr.buffer);

    // Transition to post-transition domain (`auditallow impersonate` over open domain,
    // `neverallow call/transfer` to server).
    ASSERT_THAT(WriteTaskAttr("current", kTxImpersonatePostLabel), SyscallResultIsOk());

    // 1. Send two `BINDER_TYPE_BINDER` objects (1 `impersonate`, 1 `call`, 2 `transfer`).
    const std::array<flat_binder_object, 2> two_binders = {{
        MakeLocalBinderObject(0x6000, 0x6001),
        MakeLocalBinderObject(0x7000, 0x7001),
    }};
    auto res1 = SendTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, 1, 0,
                                two_binders.data(), sizeof(two_binders), kTwoObjectOffsets.data(),
                                sizeof(kTwoObjectOffsets), BR_REPLY);
    ASSERT_TRUE(res1.Contains(BR_REPLY));
    ASSERT_EQ(res1.transactions.size(), 1u);
    ASSERT_NE(res1.transactions[0].data.ptr.buffer, 0u);
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_OK, 0);
    FreeBinderBuffer(fd_and_mapping.fd_, res1.transactions[0].data.ptr.buffer);

    // 2. Open the file under `kTxImpersonatePostLabel` and send two real `BINDER_TYPE_HANDLE`
    // objects and a `BINDER_TYPE_FD`, verifying `fd { use }` checks the file's open-time label.
    fbl::unique_fd file_fd = CreateTempFileWithContent(file_path, kTxFdContent);
    ASSERT_TRUE(file_fd);
    const TwoObjectsAndFdPayload payload = {
        .obj1 = {
            .hdr = {.type = BINDER_TYPE_HANDLE},
            .flags = kLocalObject.flags,
            .handle = client_handle,
        },
        .obj2 = {
            .hdr = {.type = BINDER_TYPE_HANDLE},
            .flags = kLocalObject.flags,
            .handle = client_handle,
        },
        .fd_obj = {
            .hdr = {.type = BINDER_TYPE_FD},
            .pad_flags = kLocalObject.flags,
            .fd = static_cast<uint32_t>(file_fd.get()),
        },
    };
    auto res2 = SendTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, 2, 0, &payload,
                                sizeof(payload), kTwoObjectsAndFdOffsets.data(),
                                sizeof(kTwoObjectsAndFdOffsets), BR_REPLY);
    ASSERT_TRUE(res2.Contains(BR_REPLY));
    ASSERT_EQ(res2.transactions.size(), 1u);
    ASSERT_NE(res2.transactions[0].data.ptr.buffer, 0u);
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_OK, 0);
    FreeBinderBuffer(fd_and_mapping.fd_, res2.transactions[0].data.ptr.buffer);
  }));

  ASSERT_TRUE(helper_forks.WaitForChild(server_pid).determined_result);
  stop_p3.poke();
  ASSERT_TRUE(helper_forks.WaitForChildren());
}

// Verifies that `binder { transfer }` denials on `BC_REPLY` fail with `BR_FAILED_REPLY` and
// `-EPERM` for both `BINDER_TYPE_BINDER` and registered `BINDER_TYPE_HANDLE` objects. On denial,
// the server stack pops and delivers `BR_TRANSACTION_COMPLETE` with `BR_OK` to the replier,
// with no `impersonate` AVC even after transitioning to a domain lacking `impersonate`.
TEST_F(BinderTest, ReplyTransferBinderDeniedReportsEperm) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  static constexpr size_t kNumDeniedObjects = 2;

  test_helper::ForkHelper helper_forks;
  helper_forks.OnlyWaitForForkedChildren();
  helper_forks.KillChildrenOnDestroy();

  pid_t server_pid = ForkContextManagerWithLabel(
      helper_forks, kReplyServerNoTransferLabel, 0, [this](const fbl::unique_fd& binder) {
        uint32_t third_party_handle = AcceptRegisteredHandle(binder.get());
        ASSERT_NE(third_party_handle, 0u);

        ASSERT_THAT(WriteTaskAttr("current", kReplyDenyImpersonateLabel), SyscallResultIsOk());

        const std::array<flat_binder_object, kNumDeniedObjects> denied_objects = {{
            kLocalObject,
            {
                .hdr = {.type = BINDER_TYPE_HANDLE},
                .flags = kLocalObject.flags,
                .handle = third_party_handle,
            },
        }};
        const binder_size_t offset = 0;

        for (uint32_t i = 0; i < denied_objects.size(); ++i) {
          auto req = ReadUntil(binder, BR_TRANSACTION);
          ASSERT_TRUE(req.Contains(BR_TRANSACTION));
          ASSERT_EQ(req.transactions.size(), 1u);
          FreeBinderBuffer(binder, req.transactions[0].data.ptr.buffer);

          auto rep_res = SendReply(binder.get(), i + 1, &denied_objects[i],
                                   sizeof(denied_objects[i]), &offset, sizeof(offset));
          ASSERT_TRUE(rep_res.Contains(BR_TRANSACTION_COMPLETE));
          ExpectExtendedError(binder, has_extended_error(), BR_OK, 0);
          ASSERT_NO_FATAL_FAILURE(
              ExpectDuplicateReplyEproto(binder.get(), has_extended_error(), i + 1));
        }
      });
  ASSERT_GT(server_pid, 0);
  ASSERT_FALSE(HasFailure());

  test_helper::Poker stop_p3 = StartThirdPartyHandleProvider(helper_forks, temp_dir_.path());
  ASSERT_TRUE(stop_p3);

  ASSERT_TRUE(RunSubprocessAs(kReplyClientLabel, [&] {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

    for (uint32_t i = 0; i < kNumDeniedObjects; ++i) {
      auto res =
          SendEmptyTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, i + 1, 0, BR_REPLY);
      ASSERT_TRUE(res.Contains(BR_TRANSACTION_COMPLETE));
      ASSERT_TRUE(res.Contains(BR_FAILED_REPLY));
      ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_FAILED_REPLY, -EPERM);
    }
  }));

  ASSERT_TRUE(helper_forks.WaitForChild(server_pid).determined_result);
  stop_p3.poke();
  ASSERT_TRUE(helper_forks.WaitForChildren());
}

// Verifies that `fd { use }` denial on `BC_REPLY` carrying `BINDER_TYPE_FD` evaluates the file's
// open-time label rather than the sender's binder open-time domain: the server opens `/dev/binder`
// as `kReplyServerOpenLabel` (which `kReplyClientLabel` holds `fd { use }` on), transitions to
// `kReplyDenyImpersonateLabel` (which `kReplyClientLabel` lacks `fd { use }` on), and opens the
// file after transitioning. On denial, the server stack pops (`BR_TRANSACTION_COMPLETE` / `BR_OK`
// to replier) and the caller receives `BR_FAILED_REPLY` (`ee.param = -EPERM`).
TEST_F(BinderTest, ReplyTransferFileDeniedReportsEperm) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  test_helper::ScopedTempDir file_dir;
  std::string file_path = file_dir.path() + "/denied_reply_file";

  test_helper::ForkHelper server_fork;
  server_fork.OnlyWaitForForkedChildren();
  server_fork.KillChildrenOnDestroy();

  pid_t server_pid = ForkContextManagerWithLabel(
      server_fork, kReplyServerOpenLabel, 0, [this, file_path](const fbl::unique_fd& binder) {
        auto req = ReadUntil(binder, BR_TRANSACTION);
        ASSERT_TRUE(req.Contains(BR_TRANSACTION));
        ASSERT_EQ(req.transactions.size(), 1u);
        FreeBinderBuffer(binder, req.transactions[0].data.ptr.buffer);

        ASSERT_THAT(WriteTaskAttr("current", kReplyDenyImpersonateLabel), SyscallResultIsOk());
        fbl::unique_fd file_fd = CreateTempFileWithContent(file_path, "secret");
        ASSERT_TRUE(file_fd);

        const binder_fd_object fd_obj = {
            .hdr = {.type = BINDER_TYPE_FD},
            .pad_flags = kLocalObject.flags,
            .fd = static_cast<uint32_t>(file_fd.get()),
        };
        const binder_size_t offset = 0;
        auto rep_res = SendReply(binder.get(), 1, &fd_obj, sizeof(fd_obj), &offset, sizeof(offset));
        ASSERT_TRUE(rep_res.Contains(BR_TRANSACTION_COMPLETE));
        ExpectExtendedError(binder, has_extended_error(), BR_OK, 0);
        ASSERT_NO_FATAL_FAILURE(ExpectDuplicateReplyEproto(binder.get(), has_extended_error(), 1));
      });
  ASSERT_GT(server_pid, 0);
  ASSERT_FALSE(HasFailure());

  ASSERT_TRUE(RunSubprocessAs(kReplyClientLabel, [&] {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

    auto res = SendEmptyTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, 1,
                                    TF_ACCEPT_FDS, BR_REPLY);
    ASSERT_TRUE(res.Contains(BR_TRANSACTION_COMPLETE));
    ASSERT_TRUE(res.Contains(BR_FAILED_REPLY));
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_FAILED_REPLY, -EPERM);
  }));

  ASSERT_TRUE(server_fork.WaitForChildren());
}

// Verifies that `binder { transfer }` and `fd { use }` denials on `BC_TRANSACTION` fail before
// queuing without emitting `BR_TRANSACTION_COMPLETE`, reporting `BR_FAILED_REPLY` with
// `BINDER_GET_EXTENDED_ERROR` `ee.param == -EPERM`.
TEST_F(BinderTest, TransactionTransferBinderAndFileDeniedReportEperm) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  test_helper::ScopedTempDir file_dir;
  std::string file_path = file_dir.path() + "/denied_tx_file";

  test_helper::Rendezvous server_done = test_helper::MakeRendezvous();
  test_helper::ForkHelper server_fork;
  server_fork.OnlyWaitForForkedChildren();
  server_fork.KillChildrenOnDestroy();

  pid_t server_pid = ForkContextManagerWithLabel(
      server_fork, kReplyServerNoTransferLabel, FLAT_BINDER_FLAG_ACCEPTS_FDS,
      [done = std::move(server_done.holder)](const fbl::unique_fd&) mutable { done.hold(); });
  ASSERT_GT(server_pid, 0);
  ASSERT_FALSE(HasFailure());

  ASSERT_TRUE(RunSubprocessAs(kReplyClientLabel, [&] {
    auto fd_and_mapping = OpenBinderAndMap(temp_dir_.path());
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());

    const binder_size_t offset = 0;

    // 1. `BINDER_TYPE_BINDER` transfer denied -> `BR_FAILED_REPLY`, `ee.param = -EPERM`.
    auto res1 = SendTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, 1, TF_ONE_WAY,
                                &kLocalObject, sizeof(kLocalObject), &offset, sizeof(offset),
                                BR_TRANSACTION_COMPLETE);
    ASSERT_TRUE(res1.Contains(BR_FAILED_REPLY));
    ASSERT_FALSE(res1.Contains(BR_TRANSACTION_COMPLETE));
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_FAILED_REPLY, -EPERM);

    // 2. `BINDER_TYPE_FD` `fd { use }` denied -> `BR_FAILED_REPLY`, `ee.param = -EPERM`.
    fbl::unique_fd file_fd = CreateTempFileWithContent(file_path, "denied");
    ASSERT_TRUE(file_fd);
    const binder_fd_object fd_obj = {
        .hdr = {.type = BINDER_TYPE_FD},
        .pad_flags = kLocalObject.flags,
        .fd = static_cast<uint32_t>(file_fd.get()),
    };
    auto res2 =
        SendTransaction(fd_and_mapping.fd_.get(), kServiceManagerHandle, 2, TF_ONE_WAY, &fd_obj,
                        sizeof(fd_obj), &offset, sizeof(offset), BR_TRANSACTION_COMPLETE);
    ASSERT_TRUE(res2.Contains(BR_FAILED_REPLY));
    ASSERT_FALSE(res2.Contains(BR_TRANSACTION_COMPLETE));
    ExpectExtendedError(fd_and_mapping.fd_, has_extended_error(), BR_FAILED_REPLY, -EPERM);
  }));

  server_done.poker.poke();
  ASSERT_TRUE(server_fork.WaitForChildren());
}

}  // namespace

class WithSEStarnix : public WithOrWithoutSEStarnix {
 public:
  pid_t SpawnManager(test_helper::ForkHelper& fork_helper, fit::closure manager_behavior) override {
    return RunInForkedProcessWithLabel(
        fork_helper, "test_u:test_r:test_binder_service_manager_t:s0", std::move(manager_behavior));
  }
  pid_t SpawnProvider(test_helper::ForkHelper& fork_helper,
                      fit::closure provider_behavior) override {
    return RunInForkedProcessWithLabel(fork_helper,
                                       "test_u:test_r:test_binder_service_provider_t:s0",
                                       std::move(provider_behavior));
  }
  pid_t SpawnClient(test_helper::ForkHelper& fork_helper, fit::closure client_behavior) override {
    return RunInForkedProcessWithLabel(fork_helper, "test_u:test_r:test_binder_service_client_t:s0",
                                       std::move(client_behavior));
  }
  void ValidateClientSecctxSeenByProvider(std::string_view secctx) override {
    // TODO(nathaniel): SELinux Test Suite uses functions from selinux/context.h for this
    // comparison; do we want to be that orthodox?
    ASSERT_STREQ(std::string(secctx).data(), "test_u:test_r:test_binder_service_client_t:s0");
  }
  bool SkipEntirely() override { return false; }

 private:
  ScopedEnforcement enforcing_ = ScopedEnforcement::SetEnforcing();
};

INSTANTIATE_TYPED_TEST_SUITE_P(BinderTest, ManagerProviderClientTest, WithSEStarnix);

}  // namespace starnix_binder
