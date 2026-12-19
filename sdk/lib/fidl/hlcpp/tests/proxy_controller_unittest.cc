// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "lib/fidl/cpp/internal/proxy_controller.h"

#include <lib/fidl/cpp/message_buffer.h>
#include <lib/fit/defer.h>
#include <lib/zx/channel.h>

#include <zxtest/zxtest.h>

#include "lib/fidl/cpp/string.h"
#include "lib/fidl/txn_header.h"
#include "testing/fidl/async_loop_for_test.h"
#include "testing/fidl/fidl_types.h"

namespace fidl {
namespace internal {
namespace {

TEST(ProxyController, Trivial) { ProxyController controller; }

TEST(ProxyController, Send) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  MessageEncoder encoder(5u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  zx_status_t status = std::numeric_limits<zx_status_t>::max();
  controller.reader().set_error_handler([&status](zx_status_t s) { status = s; });
  controller.Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(), nullptr);
  EXPECT_EQ(std::numeric_limits<zx_status_t>::max(), status);

  IncomingMessageBuffer buffer;
  HLCPPIncomingMessage message = buffer.CreateEmptyIncomingMessage();
  EXPECT_EQ(ZX_OK, message.Read(h2.get(), 0));
  EXPECT_EQ(0u, message.txid());
  EXPECT_EQ(5u, message.ordinal());

  fidl_string_t* view = message.GetBodyViewAs<fidl_string_t>();
  EXPECT_EQ(6u, view->size);
}

TEST(ProxyController, Callback) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  int callback_count = 0;
  auto handler = std::make_unique<SingleUseMessageHandler>(
      [&callback_count](HLCPPIncomingMessage&& message) {
        ++callback_count;
        EXPECT_EQ(42u, message.ordinal());
        return ZX_OK;
      },
      &zero_arg_message_type);

  zx_status_t status = std::numeric_limits<zx_status_t>::max();
  controller.reader().set_error_handler([&status](zx_status_t s) { status = s; });
  controller.Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(),
                  std::move(handler));
  EXPECT_EQ(std::numeric_limits<zx_status_t>::max(), status);

  EXPECT_EQ(0, callback_count);
  loop.RunUntilIdle();
  EXPECT_EQ(0, callback_count);

  IncomingMessageBuffer buffer;
  HLCPPIncomingMessage message = buffer.CreateEmptyIncomingMessage();
  EXPECT_EQ(ZX_OK, message.Read(h2.get(), 0));
  EXPECT_NE(0u, message.txid());
  EXPECT_EQ(3u, message.ordinal());

  zx_txid_t txid = message.txid();
  fidl_message_header_t header = {};
  fidl::InitTxnHeader(&header, txid, 42u, fidl::MessageDynamicFlags::kStrictMethod);

  EXPECT_EQ(ZX_OK, h2.write(0, &header, sizeof(fidl_message_header_t), nullptr, 0));

  EXPECT_EQ(0, callback_count);
  loop.RunUntilIdle();
  EXPECT_EQ(1, callback_count);
}

TEST(ProxyController, BadSend) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  // Bad message format.

  int error_count = 0;
  controller.reader().set_error_handler([&error_count](zx_status_t status) {
    EXPECT_EQ(ZX_ERR_PEER_CLOSED, status);
    ++error_count;
  });

  EXPECT_EQ(0, error_count);
  zx_status_t status = std::numeric_limits<zx_status_t>::max();
  controller.reader().set_error_handler([&status](zx_status_t s) { status = s; });
  controller.Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(), nullptr);
  EXPECT_EQ(ZX_ERR_BUFFER_TOO_SMALL, status);
  EXPECT_EQ(0, error_count);
  loop.RunUntilIdle();
  EXPECT_EQ(0, error_count);

  EXPECT_EQ(ZX_HANDLE_INVALID, controller.reader().channel());
}

TEST(ProxyController, BadSendNoErrorHandlerClosesChannel) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));
  zx_handle_t h1_raw = h1.get();

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  EXPECT_EQ(ZX_OK, zx_handle_check_valid(h1_raw));

  uint8_t bytes[1000] = {};
  fidl::HLCPPOutgoingMessage outgoing_msg(BytePart(bytes, sizeof(bytes)),
                                          fidl::HandleDispositionPart());
  controller.Send(&unbounded_nonnullable_string_message_type, std::move(outgoing_msg), nullptr);

  EXPECT_EQ(ZX_ERR_NOT_FOUND, zx_handle_check_valid(h1_raw));
}

TEST(ProxyController, BadReply) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  zx_status_t expected_error = ZX_ERR_NOT_SUPPORTED;
  int error_count = 0;
  controller.reader().set_error_handler([&expected_error, &error_count](zx_status_t status) {
    EXPECT_EQ(expected_error, status);
    ++error_count;
  });

  fidl_message_header_t header = {};
  fidl::InitTxnHeader(&header, 0, 42u, fidl::MessageDynamicFlags::kStrictMethod);

  EXPECT_EQ(ZX_OK, h2.write(0, &header, sizeof(fidl_message_header_t), nullptr, 0));

  EXPECT_EQ(0, error_count);
  loop.RunUntilIdle();
  EXPECT_EQ(1, error_count);

  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  header.txid = 42u;

  expected_error = ZX_ERR_NOT_FOUND;
  EXPECT_EQ(ZX_OK, h2.write(0, &header, sizeof(fidl_message_header_t), nullptr, 0));

  EXPECT_EQ(1, error_count);
  loop.RunUntilIdle();
  EXPECT_EQ(2, error_count);
}

TEST(ProxyController, ShortReply) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  int expected_error = ZX_ERR_NOT_SUPPORTED;
  int error_count = 0;
  controller.reader().set_error_handler([&expected_error, &error_count](zx_status_t status) {
    EXPECT_EQ(expected_error, status);
    ++error_count;
  });

  fidl_message_header_t header = {};
  fidl::InitTxnHeader(&header, 0, 42u, fidl::MessageDynamicFlags::kStrictMethod);

  EXPECT_EQ(ZX_OK, h2.write(0, &header, sizeof(fidl_message_header_t), nullptr, 0));

  EXPECT_EQ(0, error_count);
  loop.RunUntilIdle();
  EXPECT_EQ(1, error_count);

  expected_error = ZX_ERR_INVALID_ARGS;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  header.txid = 42u;

  EXPECT_EQ(ZX_OK, h2.write(0, "a", 1, nullptr, 0));

  EXPECT_EQ(1, error_count);
  loop.RunUntilIdle();
  EXPECT_EQ(2, error_count);
}

TEST(ProxyController, Move) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller1;
  EXPECT_EQ(ZX_OK, controller1.reader().Bind(std::move(h1)));

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  int callback_count = 0;
  auto handler = std::make_unique<SingleUseMessageHandler>(
      [&callback_count](HLCPPIncomingMessage&& message) {
        ++callback_count;
        EXPECT_EQ(42u, message.ordinal());
        return ZX_OK;
      },
      &zero_arg_message_type);

  zx_status_t status = std::numeric_limits<zx_status_t>::max();
  controller1.reader().set_error_handler([&status](zx_status_t s) { status = s; });
  controller1.Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(),
                   std::move(handler));
  EXPECT_EQ(std::numeric_limits<zx_status_t>::max(), status);

  EXPECT_EQ(0, callback_count);
  loop.RunUntilIdle();
  EXPECT_EQ(0, callback_count);

  IncomingMessageBuffer buffer;
  HLCPPIncomingMessage message = buffer.CreateEmptyIncomingMessage();
  EXPECT_EQ(ZX_OK, message.Read(h2.get(), 0));
  EXPECT_NE(0u, message.txid());
  EXPECT_EQ(3u, message.ordinal());

  ProxyController controller2 = std::move(controller1);
  EXPECT_FALSE(controller1.reader().is_bound());
  EXPECT_TRUE(controller2.reader().is_bound());

  zx_txid_t txid = message.txid();
  fidl_message_header_t header = {};
  fidl::InitTxnHeader(&header, txid, 42u, fidl::MessageDynamicFlags::kStrictMethod);

  EXPECT_EQ(ZX_OK, h2.write(0, &header, sizeof(fidl_message_header_t), nullptr, 0));

  EXPECT_EQ(0, callback_count);
  loop.RunUntilIdle();
  EXPECT_EQ(1, callback_count);
}

TEST(ProxyController, Reset) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  int callback_count = 0;
  auto handler = std::make_unique<SingleUseMessageHandler>(
      [&callback_count](HLCPPIncomingMessage&& message) {
        ++callback_count;
        EXPECT_EQ(42u, message.ordinal());
        return ZX_OK;
      },
      &zero_arg_message_type);

  zx_status_t status = std::numeric_limits<zx_status_t>::max();
  controller.reader().set_error_handler([&status](zx_status_t s) { status = s; });
  controller.Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(),
                  std::move(handler));
  EXPECT_EQ(std::numeric_limits<zx_status_t>::max(), status);

  EXPECT_EQ(0, callback_count);
  loop.RunUntilIdle();
  EXPECT_EQ(0, callback_count);

  IncomingMessageBuffer buffer;
  HLCPPIncomingMessage message = buffer.CreateEmptyIncomingMessage();
  EXPECT_EQ(ZX_OK, message.Read(h2.get(), 0));
  EXPECT_NE(0u, message.txid());
  EXPECT_EQ(3u, message.ordinal());

  controller.Reset();
  EXPECT_FALSE(controller.reader().is_bound());

  zx_txid_t txid = message.txid();
  fidl_message_header_t header = {};
  fidl::InitTxnHeader(&header, txid, 42u, fidl::MessageDynamicFlags::kStrictMethod);

  EXPECT_EQ(ZX_ERR_PEER_CLOSED, h2.write(0, &header, sizeof(fidl_message_header_t), nullptr, 0));

  EXPECT_EQ(0, callback_count);
  loop.RunUntilIdle();
  EXPECT_EQ(0, callback_count);
}

TEST(ProxyController, ReentrantDestructor) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  int destructor_count = 0;
  auto defer = fit::defer([&destructor_count, &controller]() {
    ++destructor_count;
    EXPECT_EQ(destructor_count, 1);

    MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
    StringPtr string("world!");
    fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));
    auto callback_handler = std::make_unique<SingleUseMessageHandler>(
        [](HLCPPIncomingMessage&& message) { return ZX_OK; }, &zero_arg_message_type);
    zx_status_t status = std::numeric_limits<zx_status_t>::max();
    controller.reader().set_error_handler([&status](zx_status_t s) { status = s; });
    controller.Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(),
                    std::move(callback_handler));
    EXPECT_EQ(ZX_ERR_BAD_HANDLE, status);

    controller.Reset();
  });
  auto handler = std::make_unique<SingleUseMessageHandler>(
      [defer = std::move(defer)](HLCPPIncomingMessage&& message) { return ZX_OK; },
      &zero_arg_message_type);

  zx_status_t status = std::numeric_limits<zx_status_t>::max();
  controller.reader().set_error_handler([&status](zx_status_t s) { status = s; });
  controller.Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(),
                  std::move(handler));
  EXPECT_EQ(std::numeric_limits<zx_status_t>::max(), status);

  loop.RunUntilIdle();

  EXPECT_EQ(destructor_count, 0);
  controller.Reset();
  EXPECT_EQ(destructor_count, 1);
  EXPECT_FALSE(controller.reader().is_bound());

  loop.RunUntilIdle();
  EXPECT_EQ(destructor_count, 1);
}

TEST(ProxyController, SendValidationErrorDestroysProxyController) {
  zx::channel h1, h2;
  EXPECT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  auto controller = std::make_unique<ProxyController>();
  EXPECT_EQ(ZX_OK, controller->reader().Bind(std::move(h1)));

  controller->reader().set_error_handler([&controller](zx_status_t status) {
    EXPECT_EQ(ZX_ERR_BUFFER_TOO_SMALL, status);
    controller.reset();
  });

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  // This fails validation and invokes the error handler.
  controller->Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(), nullptr);

  EXPECT_NULL(controller);
}

TEST(ProxyController, SendWriteErrorDestroysProxyController) {
  fidl::test::AsyncLoopForTest loop;

  auto controller = std::make_unique<ProxyController>();
  // Leaving the channel unbound will trigger ZX_ERR_BAD_HANDLE on write.

  controller->reader().set_error_handler([&controller](zx_status_t status) {
    EXPECT_EQ(ZX_ERR_BAD_HANDLE, status);
    controller.reset();
  });

  // Create an empty message with only a header.
  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  // Send with type = nullptr to skip validation.
  controller->Send(nullptr, encoder.GetMessage(), nullptr);

  EXPECT_NULL(controller);
}

TEST(ProxyController, ResetDestroysProxyController) {
  zx::channel h1, h2;
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));

  fidl::test::AsyncLoopForTest loop;

  auto controller = std::make_unique<ProxyController>();
  ASSERT_EQ(ZX_OK, controller->reader().Bind(std::move(h1)));

  int error_handler_destroyed = 0;
  controller->reader().set_error_handler([defer = fit::defer([&error_handler_destroyed]() {
                                            ++error_handler_destroyed;
                                          })](zx_status_t) {});

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  auto handler = std::make_unique<SingleUseMessageHandler>(
      [defer = fit::defer([&controller]() { controller.reset(); })](HLCPPIncomingMessage&&) {
        return ZX_OK;
      },
      &zero_arg_message_type);
  controller->Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(),
                   std::move(handler));

  controller->Reset();
  EXPECT_NULL(controller);
  EXPECT_EQ(1, error_handler_destroyed);
  EXPECT_EQ(ZX_OK, loop.RunUntilIdle());
}

TEST(ProxyController, MoveAssignDestroysDestination) {
  zx::channel d1, d2, s1, s2;
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &d1, &d2));
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &s1, &s2));

  fidl::test::AsyncLoopForTest loop;

  auto dst = std::make_unique<ProxyController>();
  ASSERT_EQ(ZX_OK, dst->reader().Bind(std::move(d1)));

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  auto handler = std::make_unique<SingleUseMessageHandler>(
      [defer = fit::defer([&dst]() { dst.reset(); })](HLCPPIncomingMessage&&) { return ZX_OK; },
      &zero_arg_message_type);
  dst->Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(), std::move(handler));

  ProxyController src;
  ASSERT_EQ(ZX_OK, src.reader().Bind(std::move(s1)));
  src.reader().set_error_handler([](zx_status_t) {});

  *dst = std::move(src);
  EXPECT_NULL(dst);
  EXPECT_FALSE(src.reader().is_bound());
  EXPECT_EQ(ZX_OK, loop.RunUntilIdle());
}

TEST(ProxyController, MoveAssignDestroysSource) {
  zx::channel d1, d2, s1, s2;
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &d1, &d2));
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &s1, &s2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController dst;
  ASSERT_EQ(ZX_OK, dst.reader().Bind(std::move(d1)));

  auto src = std::make_unique<ProxyController>();
  ASSERT_EQ(ZX_OK, src->reader().Bind(std::move(s1)));
  src->reader().set_error_handler([](zx_status_t) {});

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  auto handler = std::make_unique<SingleUseMessageHandler>(
      [defer = fit::defer([&src]() { src.reset(); })](HLCPPIncomingMessage&&) { return ZX_OK; },
      &zero_arg_message_type);
  src->Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(), std::move(handler));

  dst = std::move(*src);
  EXPECT_NULL(src);
  EXPECT_TRUE(dst.reader().is_bound());

  zx_signals_t pending = ZX_SIGNAL_NONE;
  EXPECT_EQ(ZX_OK, s2.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time(), &pending));
  EXPECT_TRUE(pending & ZX_CHANNEL_PEER_CLOSED);
  EXPECT_EQ(ZX_OK, loop.RunUntilIdle());
}

TEST(ProxyController, BindReentrantBindDuringUnbind) {
  zx::channel h1, h2, inner1, inner2, outer1, outer2;
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &inner1, &inner2));
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &outer1, &outer2));
  zx_handle_t outer1_raw = outer1.get();

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  ASSERT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  auto handler = std::make_unique<SingleUseMessageHandler>(
      [defer = fit::defer([&controller, &inner1] {
         EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(inner1)));
       })](HLCPPIncomingMessage&&) { return ZX_OK; },
      &zero_arg_message_type);
  controller.Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(),
                  std::move(handler));

  EXPECT_EQ(ZX_OK, controller.reader().Bind(std::move(outer1)));
  EXPECT_TRUE(controller.reader().is_bound());
  EXPECT_EQ(outer1_raw, controller.reader().channel().get());

  zx_signals_t pending = ZX_SIGNAL_NONE;
  EXPECT_EQ(ZX_OK, h2.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time(), &pending));
  EXPECT_TRUE(pending & ZX_CHANNEL_PEER_CLOSED);
  EXPECT_EQ(ZX_OK, inner2.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time(), &pending));
  EXPECT_TRUE(pending & ZX_CHANNEL_PEER_CLOSED);
  EXPECT_EQ(ZX_OK, loop.RunUntilIdle());
}

TEST(ProxyController, ResetReentrantBindAndSendDuringUnbind) {
  zx::channel h1, h2, inner1, inner2;
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &h1, &h2));
  ASSERT_EQ(ZX_OK, zx::channel::create(0, &inner1, &inner2));

  fidl::test::AsyncLoopForTest loop;

  ProxyController controller;
  ASSERT_EQ(ZX_OK, controller.reader().Bind(std::move(h1)));

  int second_destroyed = 0;
  struct State {
    ProxyController* controller;
    zx::channel* inner;
    int* second_destroyed;
  } state{&controller, &inner1, &second_destroyed};

  MessageEncoder encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
  StringPtr string("hello!");
  fidl::Encode(&encoder, &string, encoder.Alloc(sizeof(fidl_string_t)));

  auto handler = std::make_unique<SingleUseMessageHandler>(
      [defer = fit::defer([&state] {
         EXPECT_EQ(ZX_OK, state.controller->reader().Bind(std::move(*state.inner)));
         state.controller->reader().set_error_handler([](zx_status_t) {});
         MessageEncoder inner_encoder(3u, fidl::MessageDynamicFlags::kStrictMethod);
         StringPtr inner_string("world!");
         fidl::Encode(&inner_encoder, &inner_string, inner_encoder.Alloc(sizeof(fidl_string_t)));
         auto inner_handler = std::make_unique<SingleUseMessageHandler>(
             [inner_defer = fit::defer([&state] { ++(*state.second_destroyed); })](
                 HLCPPIncomingMessage&&) { return ZX_OK; },
             &zero_arg_message_type);
         state.controller->Send(&unbounded_nonnullable_string_message_type,
                                inner_encoder.GetMessage(), std::move(inner_handler));
       })](HLCPPIncomingMessage&&) { return ZX_OK; },
      &zero_arg_message_type);
  controller.Send(&unbounded_nonnullable_string_message_type, encoder.GetMessage(),
                  std::move(handler));

  controller.Reset();
  EXPECT_FALSE(controller.reader().is_bound());
  EXPECT_FALSE(controller.reader().has_error_handler());
  EXPECT_EQ(1, second_destroyed);

  zx_signals_t pending = ZX_SIGNAL_NONE;
  EXPECT_EQ(ZX_OK, h2.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time(), &pending));
  EXPECT_TRUE(pending & ZX_CHANNEL_PEER_CLOSED);
  EXPECT_EQ(ZX_OK, inner2.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time(), &pending));
  EXPECT_TRUE(pending & ZX_CHANNEL_PEER_CLOSED);
  EXPECT_EQ(ZX_OK, loop.RunUntilIdle());
}

}  // namespace
}  // namespace internal
}  // namespace fidl
