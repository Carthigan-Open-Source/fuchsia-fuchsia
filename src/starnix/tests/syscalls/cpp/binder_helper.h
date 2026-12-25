// Copyright 2025 The Fuchsia Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STARNIX_TESTS_SYSCALLS_CPP_BINDER_HELPER_H_
#define SRC_STARNIX_TESTS_SYSCALLS_CPP_BINDER_HELPER_H_

#include <fcntl.h>
#include <lib/fit/function.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/types.h>
#include <unistd.h>

#include <algorithm>
#include <initializer_list>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/android/binder.h>

#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace starnix_binder {

constexpr int kServiceManagerHandle = 0;
const size_t kBinderMMapSize = sysconf(_SC_PAGESIZE);

// Binder object owned by the calling process.
constexpr flat_binder_object kLocalObject = {
    .hdr = {.type = BINDER_TYPE_BINDER},
    .flags = 0x7f | FLAT_BINDER_FLAG_ACCEPTS_FDS,
    .binder = 0x1000,
    .cookie = 0x2000,
};

// Opens the binder device inside `dir`.
fbl::unique_fd OpenBinder(std::string_view dir);

struct ParsedMessage {
  std::vector<binder_driver_return_protocol> returns_;
};

// Parses a binder read buffer into a sequence of `binder_driver_return_protocol` commands,
// ignoring `BR_NOOP`.
ParsedMessage ParseMessage(binder_uintptr_t start, binder_size_t length);

struct __attribute__((packed)) TransactionWriteBuffer {
  const binder_driver_command_protocol command = BC_TRANSACTION;
  const struct binder_transaction_data data;
};

struct __attribute__((packed)) SgTransactionWriteBuffer {
  binder_driver_command_protocol command = BC_TRANSACTION_SG;
  struct binder_transaction_data_sg sg_data = {};
};

struct __attribute__((packed)) EnterLooperWriteBuffer {
  const binder_driver_command_protocol command = BC_ENTER_LOOPER;
};

struct __attribute__((packed)) AcquireWriteBuffer {
  const binder_driver_command_protocol command = BC_ACQUIRE;
  const uint32_t handle;
};

struct __attribute__((packed)) ReplyWriteBuffer {
  const binder_driver_command_protocol command = BC_REPLY;
  const struct binder_transaction_data data;
};

struct __attribute__((packed)) SgReplyWriteBuffer {
  binder_driver_command_protocol command = BC_REPLY_SG;
  struct binder_transaction_data_sg sg_data = {};
};

struct __attribute__((packed)) FreeBufferWriteBuffer {
  binder_driver_command_protocol command = BC_FREE_BUFFER;
  binder_uintptr_t buffer = 0;
};

struct BinderExtendedError {
  __u32 id;
  __u32 command;
  __s32 param;
};

constexpr auto kBinderGetExtendedError = _IOWR('b', 17, BinderExtendedError);

void EnterLooper(int binder_fd);
inline void EnterLooper(const fbl::unique_fd& binder_fd) { EnterLooper(binder_fd.get()); }

// Returns whether `binder_dir` advertises `/features/extended_error`, asserting that it is always
// present on Starnix.
bool HasExtendedErrorFeature(const std::string& binder_dir);

// When `has_extended_error` is true, issues `BINDER_GET_EXTENDED_ERROR` on `binder_fd` and asserts
// that the returned command and param match `expected_command` and `expected_param`.
void ExpectExtendedError(int binder_fd, bool has_extended_error,
                         binder_driver_return_protocol expected_command, __s32 expected_param);
inline void ExpectExtendedError(const fbl::unique_fd& binder, bool has_extended_error,
                                binder_driver_return_protocol expected_command,
                                __s32 expected_param) {
  ExpectExtendedError(binder.get(), has_extended_error, expected_command, expected_param);
}

// Helper to prepare a transaction that sends a single file descriptor.
struct FdTransaction {
  struct binder_fd_object fd_object;
  binder_size_t offset;
  TransactionWriteBuffer write_buffer;

  FdTransaction(uint32_t target_handle, uint32_t code, int fd);
  FdTransaction(const FdTransaction&) = delete;
  FdTransaction(FdTransaction&&) = delete;
};

// Commands returned by binder reads, excluding `BR_NOOP`, and the payloads of returned
// `BR_TRANSACTION`, `BR_REPLY`, and `BR_TRANSACTION_SEC_CTX` commands.
struct BinderReadResult {
  std::vector<binder_driver_return_protocol> commands;
  std::vector<binder_transaction_data> transactions;
  std::vector<binder_transaction_data_secctx> secctx_transactions;

  bool Contains(binder_driver_return_protocol command) const {
    return std::ranges::find(commands, command) != commands.end();
  }
};

// Writes `write_size` bytes from `write_buffer` to `binder_fd` without reading from it.
void Write(int binder_fd, const void* write_buffer, size_t write_size);
inline void Write(const fbl::unique_fd& binder, const void* write_buffer, size_t write_size) {
  Write(binder.get(), write_buffer, write_size);
}

// Writes `write_size` bytes from `write_buffer` to `binder_fd` and reads from it in a single
// `BINDER_WRITE_READ` ioctl.
BinderReadResult WriteRead(int binder_fd, const void* write_buffer, size_t write_size);
inline BinderReadResult WriteRead(const fbl::unique_fd& binder, const void* write_buffer,
                                  size_t write_size) {
  return WriteRead(binder.get(), write_buffer, write_size);
}

// Reads from `binder_fd` until any command in `commands` or a transaction failure has been
// returned, returning all accumulated commands starting with `result`.
BinderReadResult ReadUntil(int binder_fd, BinderReadResult result,
                           std::initializer_list<binder_driver_return_protocol> commands);
inline BinderReadResult ReadUntil(const fbl::unique_fd& binder, BinderReadResult result,
                                  std::initializer_list<binder_driver_return_protocol> commands) {
  return ReadUntil(binder.get(), std::move(result), commands);
}

inline BinderReadResult ReadUntil(int binder_fd,
                                  std::initializer_list<binder_driver_return_protocol> commands) {
  return ReadUntil(binder_fd, BinderReadResult(), commands);
}
inline BinderReadResult ReadUntil(const fbl::unique_fd& binder,
                                  std::initializer_list<binder_driver_return_protocol> commands) {
  return ReadUntil(binder.get(), commands);
}

// Reads from `binder_fd` until `command` or a transaction failure has been returned, returning all
// accumulated commands starting with `result`.
inline BinderReadResult ReadUntil(int binder_fd, BinderReadResult result,
                                  binder_driver_return_protocol command) {
  return ReadUntil(binder_fd, std::move(result), {command});
}
inline BinderReadResult ReadUntil(const fbl::unique_fd& binder, BinderReadResult result,
                                  binder_driver_return_protocol command) {
  return ReadUntil(binder.get(), std::move(result), {command});
}

inline BinderReadResult ReadUntil(int binder_fd, binder_driver_return_protocol command) {
  return ReadUntil(binder_fd, {command});
}
inline BinderReadResult ReadUntil(const fbl::unique_fd& binder,
                                  binder_driver_return_protocol command) {
  return ReadUntil(binder.get(), {command});
}

// Frees a received binder transaction buffer via `BC_FREE_BUFFER`.
void FreeBinderBuffer(int binder_fd, binder_uintptr_t buffer);
inline void FreeBinderBuffer(const fbl::unique_fd& binder, binder_uintptr_t buffer) {
  FreeBinderBuffer(binder.get(), buffer);
}

// Acquires a strong reference to `handle` via `BC_ACQUIRE`.
void AcquireBinderHandle(int binder_fd, uint32_t handle);
inline void AcquireBinderHandle(const fbl::unique_fd& binder, uint32_t handle) {
  AcquireBinderHandle(binder.get(), handle);
}

// Sends a two-way transaction without data to `handle` and returns the commands read afterwards.
BinderReadResult SendTwoWayTransaction(const fbl::unique_fd& binder, uint32_t handle);

// Replies without data to the transaction being handled by the calling thread and returns the
// commands read afterwards.
BinderReadResult SendEmptyReply(const fbl::unique_fd& binder);

// Returns transaction data targeting `handle` that contains `*object` at `*offset`.
binder_transaction_data TransactionDataWithObject(uint32_t handle, uint32_t flags,
                                                  const flat_binder_object* object,
                                                  const binder_size_t* offset);

// Forks a process that becomes the context manager of the binder device in `binder_dir` and runs
// `serve` with its binder file descriptor. Returns the child PID once the context manager has been
// set.
pid_t ForkContextManager(test_helper::ForkHelper& fork_helper, const std::string& binder_dir,
                         fit::function<void(const fbl::unique_fd&)> serve);

}  // namespace starnix_binder

#endif  // SRC_STARNIX_TESTS_SYSCALLS_CPP_BINDER_HELPER_H_
