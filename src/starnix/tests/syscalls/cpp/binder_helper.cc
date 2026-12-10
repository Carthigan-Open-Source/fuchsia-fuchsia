// Copyright 2025 The Fuchsia Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/starnix/tests/syscalls/cpp/binder_helper.h"

#include <fcntl.h>
#include <string.h>
#include <sys/ioctl.h>

#include <array>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/syscalls/cpp/binder/common.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"

namespace starnix_binder {

fbl::unique_fd OpenBinder(std::string_view dir) {
  return fbl::unique_fd(open((std::string(dir) + "/binder").c_str(), O_RDWR | O_CLOEXEC));
}

ParsedMessage ParseMessage(const binder_uintptr_t start, const binder_size_t length) {
  ParsedMessage m;

  const binder_uintptr_t end = start + length;

  binder_uintptr_t ptr = start;
  while (ptr < end) {
    binder_driver_return_protocol returned = *(binder_driver_return_protocol*)ptr;
    if (returned != BR_NOOP) {
      m.returns_.push_back(returned);
    }
    // `binder_driver_return_protocol` values are defined with `_IOR`/`_IO`
    // macros, encoding their payload size in the command value.
    ptr += sizeof(binder_driver_return_protocol) + _IOC_SIZE(returned);
  }
  EXPECT_EQ(ptr, end) << "binder read buffer did not parse cleanly";
  return m;
}

void EnterLooper(const fbl::unique_fd& binder_fd) {
  EnterLooperWriteBuffer write_buffer;
  struct binder_write_read write_read = {
      .write_size = sizeof(write_buffer),
      .write_consumed = 0,
      .write_buffer = (binder_uintptr_t)&write_buffer,
  };

  ASSERT_THAT(ioctl(binder_fd.get(), BINDER_WRITE_READ, &write_read), SyscallSucceeds());
}

FdTransaction::FdTransaction(uint32_t target_handle, uint32_t code, int fd)
    : fd_object{
          .hdr = {.type = BINDER_TYPE_FD},
          .pad_flags = 0x7f | FLAT_BINDER_FLAG_ACCEPTS_FDS,
          .fd = static_cast<uint32_t>(fd),
      },
      offset(0),
      write_buffer{.command = BC_TRANSACTION,
                   .data = {.target = {.handle = target_handle},
                            .code = code,
                            .flags = TF_ACCEPT_FDS,
                            .data_size = sizeof(struct binder_fd_object),
                            .offsets_size = sizeof(binder_size_t),
                            .data = {.ptr = {
                                         .buffer = (binder_uintptr_t)&fd_object,
                                         .offsets = (binder_uintptr_t)&offset,
                                     }}}} {}

void Write(const fbl::unique_fd& binder, const void* write_buffer, size_t write_size) {
  struct binder_write_read write_read = {
      .write_size = write_size,
      .write_consumed = 0,
      .write_buffer = (binder_uintptr_t)write_buffer,
  };
  EXPECT_THAT(ioctl(binder.get(), BINDER_WRITE_READ, &write_read), SyscallSucceeds());
  EXPECT_EQ(write_read.write_consumed, write_size);
}

BinderReadResult WriteRead(const fbl::unique_fd& binder, const void* write_buffer,
                           size_t write_size) {
  std::array<uint32_t, 32> read_buffer = {};
  struct binder_write_read write_read = {
      .write_size = write_size,
      .write_consumed = 0,
      .write_buffer = (binder_uintptr_t)write_buffer,
      .read_size = sizeof(read_buffer),
      .read_consumed = 0,
      .read_buffer = (binder_uintptr_t)read_buffer.data(),
  };
  EXPECT_THAT(ioctl(binder.get(), BINDER_WRITE_READ, &write_read), SyscallSucceeds());

  BinderReadResult result;
  if (write_read.read_consumed > sizeof(read_buffer)) {
    ADD_FAILURE() << "binder read_consumed (" << write_read.read_consumed
                  << ") exceeds read buffer size (" << sizeof(read_buffer) << ")";
    return result;
  }
  const char* const data = reinterpret_cast<const char*>(read_buffer.data());
  size_t offset = 0;
  while (offset < write_read.read_consumed) {
    binder_driver_return_protocol command;
    if (write_read.read_consumed - offset < sizeof(command)) {
      ADD_FAILURE() << "truncated binder return command at offset " << offset;
      return result;
    }
    memcpy(&command, data + offset, sizeof(command));
    offset += sizeof(command);
    const size_t payload_size = _IOC_SIZE(command);
    if (write_read.read_consumed - offset < payload_size) {
      ADD_FAILURE() << "truncated binder payload for command " << command << " at offset "
                    << offset;
      return result;
    }
    if (command == BR_TRANSACTION || command == BR_REPLY) {
      static_assert(sizeof(binder_transaction_data) == _IOC_SIZE(BR_TRANSACTION));
      static_assert(sizeof(binder_transaction_data) == _IOC_SIZE(BR_REPLY));
      binder_transaction_data transaction;
      memcpy(&transaction, data + offset, sizeof(transaction));
      result.transactions.push_back(transaction);
    }
    if (command != BR_NOOP) {
      result.commands.push_back(command);
    }
    // The size of the parameters of a command is encoded in its value.
    offset += payload_size;
  }
  EXPECT_EQ(offset, write_read.read_consumed) << "binder read buffer did not parse cleanly";
  return result;
}

BinderReadResult ReadUntil(const fbl::unique_fd& binder, BinderReadResult result,
                           binder_driver_return_protocol command) {
  while (!result.Contains(command) && !result.Contains(BR_DEAD_REPLY) &&
         !result.Contains(BR_FAILED_REPLY) && !result.Contains(BR_ERROR) &&
         !testing::Test::HasFailure()) {
    BinderReadResult next = WriteRead(binder, nullptr, 0);
    result.commands.insert(result.commands.end(), next.commands.begin(), next.commands.end());
    result.transactions.insert(result.transactions.end(), next.transactions.begin(),
                               next.transactions.end());
  }
  return result;
}

BinderReadResult ReadUntil(const fbl::unique_fd& binder, binder_driver_return_protocol command) {
  return ReadUntil(binder, BinderReadResult(), command);
}

BinderReadResult SendTwoWayTransaction(const fbl::unique_fd& binder, uint32_t handle) {
  const TransactionWriteBuffer transaction = {
      .command = BC_TRANSACTION,
      .data = {.target = {.handle = handle}},
  };
  return WriteRead(binder, &transaction, sizeof(transaction));
}

BinderReadResult SendEmptyReply(const fbl::unique_fd& binder) {
  const ReplyWriteBuffer reply = {.command = BC_REPLY, .data = {}};
  return WriteRead(binder, &reply, sizeof(reply));
}

binder_transaction_data TransactionDataWithObject(uint32_t handle, uint32_t flags,
                                                  const flat_binder_object* object,
                                                  const binder_size_t* offset) {
  return {
      .target = {.handle = handle},
      .flags = flags,
      .data_size = sizeof(*object),
      .offsets_size = sizeof(*offset),
      .data = {.ptr = {.buffer = (binder_uintptr_t)object, .offsets = (binder_uintptr_t)offset}},
  };
}

pid_t ForkContextManager(test_helper::ForkHelper& fork_helper, const std::string& binder_dir,
                         fit::function<void(const fbl::unique_fd&)> serve) {
  auto ready = test_helper::MakeRendezvous();
  pid_t child_pid = fork_helper.RunInForkedProcess([&] {
    auto fd_and_mapping = OpenBinderAndMap(binder_dir);
    ASSERT_TRUE(fd_and_mapping.fd_);
    ASSERT_THAT(fd_and_mapping.mapping_, SyscallResultIsOk());
    ASSERT_THAT(ioctl(fd_and_mapping.fd_.get(), BINDER_SET_CONTEXT_MGR, 0), SyscallSucceeds());
    ASSERT_NO_FATAL_FAILURE(EnterLooper(fd_and_mapping.fd_));
    ready.poker.poke();
    serve(fd_and_mapping.fd_);
  });
  // Close the parent's copy of the pipe's write side, so that `hold()` returns if the child exits
  // without poking.
  ready.poker = test_helper::Poker();
  ready.holder.hold();
  return child_pid;
}

}  // namespace starnix_binder
