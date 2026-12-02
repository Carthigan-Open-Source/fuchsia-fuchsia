// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/fidl/cpp/transaction_header.h>
#include <lib/fidl/cpp/wire/incoming_message.h>
#include <lib/fidl/cpp/wire/internal/transport_channel.h>
#include <lib/fidl/cpp/wire/message_storage.h>
#include <lib/fit/function.h>
#include <lib/zx/eventpair.h>
#include <pthread.h>
#include <zircon/compiler.h>
#include <zircon/syscalls/object.h>

#include <atomic>
#include <cstring>
#include <optional>
#include <vector>

#include <zxtest/zxtest.h>

TEST(ChannelTransport, Success) {
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);
  async_dispatcher_t* dispatcher = loop.dispatcher();

  zx::channel ch1, ch2;
  ASSERT_OK(zx::channel::create(0, &ch1, &ch2));
  fidl_message_header_t message;
  fidl::InitTxnHeader(&message, 123, 456, fidl::MessageDynamicFlags::kStrictMethod);
  ASSERT_OK(ch2.write(0, &message, sizeof(message), nullptr, 0));

  bool success = false;
  fidl::internal::ChannelWaiter waiter(
      ch1.get(), dispatcher,
      [&success](fidl::IncomingHeaderAndMessage&,
                 const fidl::internal::MessageStorageViewBase* storage_view) { success = true; },
      [](fidl::UnbindInfo) { ZX_PANIC("shouldn't get here"); });
  ASSERT_OK(waiter.Begin());

  loop.RunUntilIdle();
  ASSERT_TRUE(success);
}

TEST(ChannelTransport, Failure) {
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);
  async_dispatcher_t* dispatcher = loop.dispatcher();

  zx::channel ch1, ch2;
  ASSERT_OK(zx::channel::create(0, &ch1, &ch2));
  ch2.reset();

  std::optional<fidl::UnbindInfo> failure;
  fidl::internal::ChannelWaiter waiter(
      ch1.get(), dispatcher,
      [](fidl::IncomingHeaderAndMessage&, fidl::internal::MessageStorageViewBase*) {
        ZX_PANIC("shouldn't get here");
      },
      [&failure](fidl::UnbindInfo info) { failure = info; });
  ASSERT_OK(waiter.Begin());

  loop.RunUntilIdle();
  ASSERT_TRUE(failure.has_value());
  ASSERT_EQ(ZX_ERR_PEER_CLOSED, failure->status());
}

namespace {

__NO_INLINE void OccupyStackAndRun(fit::inline_function<void()> fn) {
  // Occupy 16 KiB on the (unsafe) stack across `fn()` so any 64 KiB stack
  // allocation inside `ChannelWaiter::HandleWaitFinished` is guaranteed to
  // overflow a 64 KiB thread stack.
  __UNINITIALIZED volatile uint8_t occupied[16 * 1024];
  volatile uint8_t* ptr = occupied;
  __asm__ volatile("" : "+r"(ptr) : : "memory");
  ptr[0] = 0xab;
  ptr[sizeof(occupied) - 1] = 0xcd;
  fn();
  ZX_ASSERT(ptr[0] == 0xab && ptr[sizeof(occupied) - 1] == 0xcd);
}

struct SmallStackWaiterResult {
  zx_status_t begin_status = ZX_ERR_INTERNAL;
  zx_status_t run_status = ZX_ERR_INTERNAL;
  bool failed = false;
  uint32_t byte_actual = 0;
  uint32_t handle_actual = 0;
  uint32_t storage_capacity = 0;
  zx_koid_t received_handle_koid = ZX_KOID_INVALID;
  bool payload_matches = false;
};

struct SmallStackThreadArgs {
  zx_handle_t channel = ZX_HANDLE_INVALID;
  const std::vector<uint8_t>* expected_bytes = nullptr;
  SmallStackWaiterResult* out = nullptr;
};

void* RunChannelWaiterOnSmallStack(void* raw_args) {
  auto* args = static_cast<SmallStackThreadArgs*>(raw_args);
  OccupyStackAndRun([args] {
    async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
    fidl::internal::ChannelWaiter waiter(
        args->channel, loop.dispatcher(),
        [args](fidl::IncomingHeaderAndMessage& msg,
               fidl::internal::MessageStorageViewBase* storage_view) {
          auto* channel_view = static_cast<fidl::ChannelMessageStorageView*>(storage_view);
          args->out->byte_actual = msg.byte_actual();
          args->out->handle_actual = msg.handle_actual();
          args->out->storage_capacity = channel_view->bytes.capacity;
          if (msg.byte_actual() == args->expected_bytes->size()) {
            args->out->payload_matches =
                std::memcmp(msg.bytes(), args->expected_bytes->data(), msg.byte_actual()) == 0;
          }
          if (msg.handle_actual() > 0) {
            zx_info_handle_basic_t info{};
            if (zx_object_get_info(msg.handles()[0], ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                   nullptr, nullptr) == ZX_OK) {
              args->out->received_handle_koid = info.koid;
            }
          }
        },
        [args](fidl::UnbindInfo) { args->out->failed = true; });
    args->out->begin_status = waiter.Begin();
    if (args->out->begin_status == ZX_OK) {
      args->out->run_status = loop.RunUntilIdle();
    }
  });
  return nullptr;
}

}  // namespace

TEST(ChannelTransport, SmallStackInlineAndBoxedMessages) {
  struct TestCase {
    size_t num_bytes;
    bool attach_handle;
    uint32_t expected_capacity;
  };
  constexpr TestCase kCases[] = {
      {.num_bytes = sizeof(fidl_message_header_t),
       .attach_handle = false,
       .expected_capacity = fidl::internal::kMaxMessageSizeOnStack},
      {.num_bytes = fidl::internal::kMaxMessageSizeOnStack,
       .attach_handle = false,
       .expected_capacity = fidl::internal::kMaxMessageSizeOnStack},
      {.num_bytes = fidl::internal::kMaxMessageSizeOnStack + FIDL_ALIGNMENT,
       .attach_handle = false,
       .expected_capacity = fidl::internal::kMaxMessageSizeOnStack + FIDL_ALIGNMENT},
      {.num_bytes = 1003,
       .attach_handle = false,
       .expected_capacity = static_cast<uint32_t>(FIDL_ALIGN(1003))},
      {.num_bytes = 4096, .attach_handle = true, .expected_capacity = 4096},
      {.num_bytes = ZX_CHANNEL_MAX_MSG_BYTES,
       .attach_handle = true,
       .expected_capacity = ZX_CHANNEL_MAX_MSG_BYTES},
  };

  for (const TestCase& tc : kCases) {
    zx::channel ch1, ch2;
    ASSERT_OK(zx::channel::create(0, &ch1, &ch2));

    std::vector<uint8_t> payload(tc.num_bytes);
    for (size_t i = sizeof(fidl_message_header_t); i < payload.size(); ++i) {
      payload[i] = static_cast<uint8_t>((i * 31u + 7u) & 0xffu);
    }
    auto* hdr = reinterpret_cast<fidl_message_header_t*>(payload.data());
    fidl::InitTxnHeader(hdr, 123, 456, fidl::MessageDynamicFlags::kStrictMethod);

    zx::eventpair ep_keep;
    zx_koid_t expected_koid = ZX_KOID_INVALID;
    if (tc.attach_handle) {
      zx::eventpair ep_send;
      ASSERT_OK(zx::eventpair::create(0, &ep_send, &ep_keep));
      zx_info_handle_basic_t info{};
      ASSERT_OK(ep_send.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
      expected_koid = info.koid;
      zx_handle_t raw_handle = ep_send.release();
      ASSERT_OK(
          ch2.write(0, payload.data(), static_cast<uint32_t>(payload.size()), &raw_handle, 1));
    } else {
      ASSERT_OK(ch2.write(0, payload.data(), static_cast<uint32_t>(payload.size()), nullptr, 0));
    }

    SmallStackWaiterResult result;
    SmallStackThreadArgs thread_args{
        .channel = ch1.get(),
        .expected_bytes = &payload,
        .out = &result,
    };

    pthread_attr_t attr;
    ASSERT_EQ(0, pthread_attr_init(&attr));
    ASSERT_EQ(0, pthread_attr_setstacksize(&attr, 64 * 1024));
    pthread_t thread;
    int create_err = pthread_create(&thread, &attr, &RunChannelWaiterOnSmallStack, &thread_args);
    ASSERT_EQ(0, pthread_attr_destroy(&attr));
    ASSERT_EQ(0, create_err);
    ASSERT_EQ(0, pthread_join(thread, nullptr));

    EXPECT_OK(result.begin_status);
    EXPECT_OK(result.run_status);
    EXPECT_FALSE(result.failed);
    EXPECT_EQ(tc.num_bytes, result.byte_actual);
    EXPECT_EQ(tc.expected_capacity, result.storage_capacity);
    EXPECT_TRUE(result.payload_matches);
    if (tc.attach_handle) {
      EXPECT_EQ(1u, result.handle_actual);
      EXPECT_EQ(expected_koid, result.received_handle_koid);
    } else {
      EXPECT_EQ(0u, result.handle_actual);
    }
  }
}
