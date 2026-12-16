// Copyright 2025 The Fuchsia Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STARNIX_TESTS_SYSCALLS_CPP_BINDER_HELPER_H_
#define SRC_STARNIX_TESTS_SYSCALLS_CPP_BINDER_HELPER_H_

#include <fcntl.h>
#include <lib/fit/function.h>
#include <sys/mount.h>
#include <sys/types.h>

#include <algorithm>
#include <string>
#include <string_view>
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

void EnterLooper(const fbl::unique_fd& binder_fd);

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
// `BR_TRANSACTION` and `BR_REPLY` commands.
struct BinderReadResult {
  std::vector<binder_driver_return_protocol> commands;
  std::vector<binder_transaction_data> transactions;

  bool Contains(binder_driver_return_protocol command) const {
    return std::ranges::find(commands, command) != commands.end();
  }
};

// Writes `write_size` bytes from `write_buffer` to `binder` without reading from it.
void Write(const fbl::unique_fd& binder, const void* write_buffer, size_t write_size);

// Writes `write_size` bytes from `write_buffer` to `binder` and reads from it in a single
// `BINDER_WRITE_READ` ioctl.
BinderReadResult WriteRead(const fbl::unique_fd& binder, const void* write_buffer,
                           size_t write_size);

// Reads from `binder` until `command` or a transaction failure has been returned, returning all
// accumulated commands starting with `result`.
BinderReadResult ReadUntil(const fbl::unique_fd& binder, BinderReadResult result,
                           binder_driver_return_protocol command);

BinderReadResult ReadUntil(const fbl::unique_fd& binder, binder_driver_return_protocol command);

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
