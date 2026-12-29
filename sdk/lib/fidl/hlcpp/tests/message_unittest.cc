// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/test/handles/cpp/fidl.h>
#include <lib/fidl/cpp/message.h>
#include <lib/zx/channel.h>
#include <lib/zx/event.h>
#include <lib/zx/eventpair.h>

#include <thread>

#include <zxtest/zxtest.h>

namespace {

TEST(Message, BasicTests) {
  uint8_t byte_buffer[ZX_CHANNEL_MAX_MSG_BYTES];
  zx_handle_info_t handle_info_buffer[ZX_CHANNEL_MAX_MSG_HANDLES];
  zx_handle_disposition_t handle_disposition_buffer[ZX_CHANNEL_MAX_MSG_HANDLES];

  fidl_message_header_t header = {
      .txid = 5u,
      .ordinal = 42u,
  };
  char data[4] = "abc";
  fidl_string_t str = {
      .size = 3,
      .data = data,
  };
  memcpy(byte_buffer, &header, sizeof(header));
  memcpy(byte_buffer + sizeof(header), &str, sizeof(str));
  memcpy(byte_buffer + sizeof(header) + sizeof(str), data, 3);
  memset(byte_buffer + sizeof(header) + sizeof(str), 0, 5);

  fidl::HLCPPOutgoingMessage outgoing_message(
      fidl::BytePart(byte_buffer, ZX_CHANNEL_MAX_MSG_BYTES, sizeof(header) + sizeof(str) + 8),
      fidl::HandleDispositionPart(handle_disposition_buffer, ZX_CHANNEL_MAX_MSG_HANDLES));

  EXPECT_EQ(outgoing_message.txid(), 5u);
  EXPECT_EQ(outgoing_message.ordinal(), 42u);

  fidl::BytePart payload = fidl::BytePart(outgoing_message.body_view().bytes(), 0);
  fidl_string_t* payload_str = reinterpret_cast<fidl_string_t*>(payload.data());
  EXPECT_EQ(3, payload_str->size);
  EXPECT_STREQ("abc", payload_str->data);

  zx::channel h1, h2;
  EXPECT_EQ(zx::channel::create(0, &h1, &h2), ZX_OK);

  ASSERT_EQ(ZX_OK, outgoing_message.Write(h1.get(), 0u));

  memset(byte_buffer, 0, ZX_CHANNEL_MAX_MSG_BYTES);

  EXPECT_EQ(outgoing_message.txid(), 0u);
  EXPECT_EQ(outgoing_message.ordinal(), 0u);

  fidl::HLCPPIncomingMessage incoming_message(
      fidl::BytePart(byte_buffer, ZX_CHANNEL_MAX_MSG_BYTES),
      fidl::HandleInfoPart(handle_info_buffer, ZX_CHANNEL_MAX_MSG_HANDLES));
  ASSERT_EQ(ZX_OK, incoming_message.Read(h2.get(), 0u));

  EXPECT_EQ(incoming_message.txid(), 5u);
  EXPECT_EQ(incoming_message.ordinal(), 42u);
}

TEST(Message, ReadErrorCodes) {
  // Create a Message buffer.
  constexpr size_t kBufferSize = 100;
  uint8_t byte_buffer[kBufferSize];
  fidl::HLCPPIncomingMessage message(fidl::BytePart::WrapEmpty(byte_buffer),
                                     fidl::HandleInfoPart());

  // Create a channel.
  zx::channel client, server;
  EXPECT_OK(zx::channel::create(0, &client, &server));

  // Read from an empty channel.
  EXPECT_EQ(message.Read(client.get(), /*flags=*/0), ZX_ERR_SHOULD_WAIT);

  // Read with invalid flags.
  EXPECT_EQ(message.Read(client.get(), /*flags=*/~0), ZX_ERR_NOT_SUPPORTED);

  // Read a message smaller than the FIDL header size.
  {
    uint8_t write_buffer[1] = {0};
    EXPECT_OK(
        server.write(/*flags=*/0, &write_buffer, sizeof(write_buffer), /*handles=*/nullptr, 0));
    EXPECT_EQ(message.Read(client.get(), /*flags=*/0), ZX_ERR_INVALID_ARGS);
  }

  // Read a message larger than our receive buffer.
  {
    uint8_t write_buffer[kBufferSize + 1];
    memset(write_buffer, 0xff, sizeof(write_buffer));
    EXPECT_OK(
        server.write(/*flags=*/0, &write_buffer, sizeof(write_buffer), /*handles=*/nullptr, 0));
    EXPECT_EQ(message.Read(client.get(), /*flags=*/ZX_CHANNEL_READ_MAY_DISCARD),
              ZX_ERR_BUFFER_TOO_SMALL);
  }

  // Read from closed channel.
  server.reset();
  EXPECT_EQ(message.Read(client.get(), /*flags=*/0), ZX_ERR_PEER_CLOSED);
}

TEST(Message, ReadClosesHandlesAndResetsOnShortMessage) {
  constexpr uint32_t kBufferSize = 64;
  uint8_t byte_buffer[kBufferSize] = {};
  zx_handle_info_t handle_buffer[1] = {};
  fidl::HLCPPIncomingMessage message(fidl::BytePart::WrapEmpty(byte_buffer),
                                     fidl::HandleInfoPart::WrapEmpty(handle_buffer));

  zx::channel client, server;
  ASSERT_OK(zx::channel::create(0, &client, &server));

  // Simulate a reused message with stale byte and handle lengths.
  message.resize_bytes(32);
  message.handles().set_actual(1);

  zx::eventpair local, remote;
  ASSERT_OK(zx::eventpair::create(0, &local, &remote));
  zx_handle_t raw_handle = remote.release();
  uint8_t write_buffer[sizeof(fidl_message_header_t) - 1] = {};
  ASSERT_OK(server.write(/*flags=*/0, write_buffer, sizeof(write_buffer), &raw_handle, 1));

  EXPECT_EQ(message.Read(client.get(), /*flags=*/0), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(message.bytes().actual(), 0u);
  EXPECT_EQ(message.body_view().bytes().actual(), 0u);
  EXPECT_EQ(message.handles().actual(), 0u);
  EXPECT_FALSE(message.has_header());

  // The handle attached to the truncated message must be closed rather than leaked.
  zx_signals_t observed = ZX_SIGNAL_NONE;
  EXPECT_OK(local.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed));
  EXPECT_TRUE(observed & ZX_EVENTPAIR_PEER_CLOSED);
}

TEST(Message, ResizeBytesShorterThanHeader) {
  constexpr uint32_t kBufferSize = 64;
  constexpr uint32_t kLargerSize = 32;
  uint8_t byte_buffer[kBufferSize] = {};

  auto verify_resize = [&](auto& message, auto check_fn) {
    for (uint32_t size = 0; size < sizeof(fidl_message_header_t); ++size) {
      message.resize_bytes(kLargerSize);
      EXPECT_EQ(message.bytes().actual(), kLargerSize);
      EXPECT_EQ(message.body_view().bytes().actual(), kLargerSize - sizeof(fidl_message_header_t));

      message.resize_bytes(size);
      EXPECT_EQ(message.bytes().actual(), size);
      EXPECT_EQ(message.body_view().bytes().actual(), 0u);
      EXPECT_FALSE(message.has_header());
      EXPECT_FALSE(message.has_only_header());

      const char* error_msg = nullptr;
      EXPECT_EQ(check_fn(message, &error_msg), ZX_ERR_BUFFER_TOO_SMALL);
    }

    message.resize_bytes(sizeof(fidl_message_header_t));
    EXPECT_EQ(message.bytes().actual(), sizeof(fidl_message_header_t));
    EXPECT_EQ(message.body_view().bytes().actual(), 0u);
    EXPECT_TRUE(message.has_header());
    EXPECT_TRUE(message.has_only_header());
  };

  {
    fidl::HLCPPIncomingMessage message(fidl::BytePart::WrapEmpty(byte_buffer),
                                       fidl::HandleInfoPart());
    verify_resize(message,
                  [](auto& msg, const char** error_msg) { return msg.Decode(nullptr, error_msg); });
  }

  {
    fidl::HLCPPOutgoingMessage message(fidl::BytePart::WrapEmpty(byte_buffer),
                                       fidl::HandleDispositionPart());
    verify_resize(message, [](auto& msg, const char** error_msg) {
      return msg.Validate(nullptr, error_msg);
    });
  }
}

TEST(Message, CallRejectsReplyShorterThanHeader) {
  auto run_call = [](uint32_t reply_size, zx::handle reply_handle, zx_status_t expected_status) {
    zx::channel client, server;
    ASSERT_OK(zx::channel::create(0, &client, &server));

    std::thread server_thread(
        [server = std::move(server), reply_size, reply_handle = std::move(reply_handle)]() mutable {
          zx_signals_t pending = ZX_SIGNAL_NONE;
          ASSERT_OK(server.wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                    zx::time::infinite(), &pending));
          ASSERT_TRUE(pending & ZX_CHANNEL_READABLE);

          fidl_message_header_t request_header = {};
          uint32_t actual_bytes = 0u;
          uint32_t actual_handles = 0u;
          ASSERT_OK(server.read(0, &request_header, nullptr, sizeof(request_header), 0,
                                &actual_bytes, &actual_handles));
          ASSERT_EQ(actual_bytes, sizeof(request_header));

          uint8_t reply_bytes[sizeof(fidl_message_header_t)] = {};
          memcpy(reply_bytes, &request_header, sizeof(request_header));
          zx_handle_t raw_handle = reply_handle.release();
          uint32_t num_handles = raw_handle != ZX_HANDLE_INVALID ? 1u : 0u;
          ASSERT_OK(server.write(0, reply_bytes, reply_size,
                                 num_handles > 0 ? &raw_handle : nullptr, num_handles));
        });

    fidl_message_header_t request_header = {
        .ordinal = 42u,
    };
    uint8_t request_bytes[sizeof(request_header)] = {};
    memcpy(request_bytes, &request_header, sizeof(request_header));
    fidl::HLCPPOutgoingMessage request(fidl::BytePart::WrapFull(request_bytes),
                                       fidl::HandleDispositionPart());

    uint8_t response_bytes[64] = {};
    zx_handle_info_t response_handles[1] = {};
    fidl::HLCPPIncomingMessage response(fidl::BytePart::WrapEmpty(response_bytes),
                                        fidl::HandleInfoPart::WrapEmpty(response_handles));
    // Simulate a reused response with stale byte and handle lengths to verify
    // truncated replies reset both instead of retaining stale sizes or double-closing handles.
    response.resize_bytes(32);
    response.handles().set_actual(1);

    EXPECT_EQ(request.Call(client.get(), /*flags=*/0, ZX_TIME_INFINITE, &response),
              expected_status);
    if (expected_status == ZX_OK) {
      EXPECT_EQ(response.bytes().actual(), reply_size);
      EXPECT_EQ(response.body_view().bytes().actual(), reply_size - sizeof(fidl_message_header_t));
      EXPECT_EQ(response.handles().actual(), 0u);
      EXPECT_TRUE(response.has_header());
      EXPECT_EQ(response.ordinal(), 42u);
    } else {
      EXPECT_EQ(response.bytes().actual(), 0u);
      EXPECT_EQ(response.body_view().bytes().actual(), 0u);
      EXPECT_EQ(response.handles().actual(), 0u);
      EXPECT_FALSE(response.has_header());
    }

    server_thread.join();
  };

  // zx_channel_call_etc matches replies using the leading 4-byte txid.
  for (uint32_t reply_size : {static_cast<uint32_t>(sizeof(zx_txid_t)), 8u,
                              static_cast<uint32_t>(sizeof(fidl_message_header_t) - 1)}) {
    run_call(reply_size, zx::handle(), ZX_ERR_INVALID_ARGS);
  }

  // Handles attached to a truncated reply must be closed rather than leaked.
  {
    zx::eventpair local, remote;
    ASSERT_OK(zx::eventpair::create(0, &local, &remote));
    run_call(sizeof(zx_txid_t), std::move(remote), ZX_ERR_INVALID_ARGS);
    zx_signals_t observed = ZX_SIGNAL_NONE;
    EXPECT_OK(local.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed));
    EXPECT_TRUE(observed & ZX_EVENTPAIR_PEER_CLOSED);
  }

  // A full header-only reply succeeds.
  run_call(sizeof(fidl_message_header_t), zx::handle(), ZX_OK);
}

TEST(MessagePart, IsStlContainerTest) {
  EXPECT_EQ(sizeof(uint8_t), sizeof(fidl::BytePart::value_type));
  EXPECT_EQ(sizeof(zx_handle_t), sizeof(fidl::HandlePart::value_type));

  EXPECT_EQ(sizeof(const uint8_t*), sizeof(fidl::BytePart::const_iterator));
  EXPECT_EQ(sizeof(const zx_handle_t*), sizeof(fidl::HandlePart::const_iterator));
}

TEST(MessagePart, Size) {
  fidl::HLCPPOutgoingMessage message;

  EXPECT_EQ(message.bytes().size(), 0u);

  uint8_t dummy_msg[42];
  fidl::MessagePart msg(dummy_msg, 42, 10);

  EXPECT_EQ(msg.size(), 10u);

  fidl::MessagePart new_msg = std::move(msg);

  EXPECT_EQ(new_msg.size(), 10u);
  EXPECT_EQ(msg.size(), 0u);
}

TEST(MessagePart, WrapArray) {
  uint8_t dummy[42];

  auto full = fidl::MessagePart<uint8_t>::WrapFull(dummy);
  EXPECT_EQ(full.data(), dummy);
  EXPECT_EQ(full.actual(), 42);
  EXPECT_EQ(full.capacity(), 42);

  auto empty = fidl::MessagePart<uint8_t>::WrapEmpty(dummy);
  EXPECT_EQ(empty.data(), dummy);
  EXPECT_EQ(empty.actual(), 0);
  EXPECT_EQ(empty.capacity(), 42);
}

}  // namespace
